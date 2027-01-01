//! Coerces driver values into JSON, capping oversized cells so one CLOB
//! cannot blow up a whole response: the port of the TypeScript build's
//! src/db/normalize.ts, plus how JSON.stringify wrote the driver values that
//! normalize left alone.

use std::fmt::Write as _;

use chrono::{
    DateTime, Datelike, MappedLocalTime, NaiveDateTime, Offset, TimeDelta, TimeZone, Timelike, Utc,
};
use serde_json::{Value, json};

use crate::json::js_number;

/// A value as a driver produced it, standing for the JavaScript value the
/// TypeScript build's driver produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    /// Binary data, a Node Buffer in the TypeScript build: [`normalize`]
    /// writes it as hex, [`raw_json`] as a Buffer.
    Bytes(Vec<u8>),
    /// A JS Date.
    Timestamp(DateTime<Utc>),
    /// An already-JSON value (parsed json columns, interval objects, point objects).
    Json(Value),
    /// A JS array the driver produced (Postgres arrays, SQL Server duplicate column names).
    List(Vec<Cell>),
}

/// normalize.ts, except for Bytes: Bytes -> "0x" and upper-case hex
/// ([`hex`]), then capped like Text (normalize.ts decoded them as lossy
/// UTF-8, which lost bytes); Text capped; Timestamp -> [`iso_millis`];
/// Number -> [`js_number`]; Null/Bool as is; Json as is; List -> Array of
/// [`raw_json`] (normalize leaves arrays alone).
///
/// The cap is in UTF-8 bytes, 0 disabling it: a longer cell is cut at a
/// character boundary and marked
/// `"{truncate_utf8(s, max_cell)}... [truncated, {len} bytes total]"`.
/// For Bytes the cap counts the hex string's bytes, "0x" included.
pub fn normalize(cell: &Cell, max_cell: usize) -> Value {
    match cell {
        Cell::Text(s) => Value::String(cap(s, max_cell)),
        Cell::Bytes(bytes) => Value::String(cap(&hex(bytes), max_cell)),
        other => raw_json(other),
    }
}

/// Bytes as "0x" and two upper-case hex digits per byte, as SQL Server
/// prints binary. Every byte stays readable, so different values never
/// give the same text (lossy UTF-8 turned invalid bytes into U+FFFD).
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + 2 * bytes.len());
    out.push_str("0x");
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02X}");
    }
    out
}

fn cap(s: &str, max_cell: usize) -> String {
    if max_cell > 0 && s.len() > max_cell {
        format!(
            "{}... [truncated, {} bytes total]",
            truncate_utf8(s, max_cell),
            s.len()
        )
    } else {
        s.to_owned()
    }
}

/// How JSON.stringify writes a raw driver value: Text uncapped, Bytes as
/// {"type":"Buffer","data":[..]}, Timestamp as [`iso_millis`], Number via
/// [`js_number`], List recursively.
pub fn raw_json(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Number(x) => js_number(*x),
        Cell::Text(s) => Value::String(s.clone()),
        Cell::Bytes(bytes) => json!({"type": "Buffer", "data": bytes}),
        Cell::Timestamp(t) => Value::String(iso_millis(t)),
        Cell::Json(v) => v.clone(),
        Cell::List(items) => Value::Array(items.iter().map(raw_json).collect()),
    }
}

/// The longest prefix of at most max_bytes bytes that ends on a char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The most significant digits a double round-trips for every decimal.
/// A database decimal with more comes back as its exact text, so an ID
/// past 2^53 in a numeric(19,0) column keeps every digit.
pub const MAX_NUMBER_DIGITS: usize = 15;

/// The significant digits of plain decimal text (no exponent): the
/// digits from the first non-zero digit to the last non-zero one. The
/// sign, the decimal point and leading and trailing zeros do not count,
/// so "1.5", "0.0015" and "150000000000000000000" have 2 and "0" has 0.
pub fn significant_digits(decimal: &str) -> usize {
    decimal
        .trim_matches(|c: char| !c.is_ascii_digit() || c == '0')
        .bytes()
        .filter(u8::is_ascii_digit)
        .count()
}

/// Date.prototype.toISOString: YYYY-MM-DDTHH:MM:SS.mmmZ, milliseconds
/// truncated; years outside 0..=9999 as a sign plus six digits (+010000,
/// -000001).
pub fn iso_millis(t: &DateTime<Utc>) -> String {
    let year = t.year();
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        let sign = if year < 0 { '-' } else { '+' };
        format!("{sign}{:06}", year.unsigned_abs())
    };
    format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        // A leap second, which a JS Date cannot hold, reads as the second
        // it repeats.
        t.nanosecond() % 1_000_000_000 / 1_000_000
    )
}

/// new Date(y, m, d, h, mi, s, ms) in the process's local time zone
/// (chrono::Local honours TZ): an ambiguous local time takes the earlier
/// instant; a skipped one is read with the offset in force before the gap
/// (so 02:30 on a spring-forward day becomes 03:30 local).
pub fn local_to_utc(ndt: NaiveDateTime) -> DateTime<Utc> {
    local_to_utc_in(&chrono::Local, ndt)
}

/// [`local_to_utc`] in the time zone `tz`.
pub(crate) fn local_to_utc_in<Tz: TimeZone>(tz: &Tz, ndt: NaiveDateTime) -> DateTime<Utc> {
    match tz.from_local_datetime(&ndt) {
        MappedLocalTime::Single(t) => return t.to_utc(),
        MappedLocalTime::Ambiguous(a, b) => {
            // chrono::Local also reports the first second after a repeated
            // span (the wall time a fall-back jumps back from) as ambiguous,
            // with one candidate whose offset is not in force at its own
            // instant: drop that one. And not `earliest()`: chrono::Local
            // orders the two by offset, not by time, so the first can be the
            // later instant.
            let in_force = |t: &DateTime<Tz>| {
                tz.offset_from_utc_datetime(&t.naive_utc()).fix() == t.offset().fix()
            };
            let earlier = a.to_utc().min(b.to_utc());
            return [a, b]
                .into_iter()
                .filter(|t| in_force(t))
                .map(|t| t.to_utc())
                .min()
                .unwrap_or(earlier);
        }
        MappedLocalTime::None => {}
    }
    // A gap. The offset a day earlier is the one in force before it, as
    // ECMAScript's UTC(t) and Temporal's "compatible" disambiguation read it.
    let day_before = ndt.checked_sub_signed(TimeDelta::days(1)).unwrap_or(ndt);
    let before = tz.offset_from_utc_datetime(&day_before).fix();
    ndt.checked_sub_offset(before).unwrap_or(ndt).and_utc()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use chrono::{FixedOffset, Local, NaiveDate};
    use serde_json::json;

    use super::*;
    use crate::json::stringify_pretty;

    fn text(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }

    fn local(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, mi, s)
            .unwrap()
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        local(y, m, d, h, mi, s).and_utc()
    }

    // The cases of normalize.test.ts, in order.

    #[test]
    fn leaves_an_under_cap_string_alone() {
        assert_eq!(normalize(&text("short"), 100), json!("short"));
    }

    #[test]
    fn leaves_non_string_values_untouched() {
        assert_eq!(normalize(&Cell::Number(42.0), 5), json!(42));
        assert_eq!(normalize(&Cell::Null, 5), Value::Null);
        assert_eq!(normalize(&Cell::Bool(true), 5), json!(true));
    }

    #[test]
    fn renders_a_timestamp_as_an_iso_string() {
        let t = utc(2026, 7, 29, 12, 34, 56);
        assert_eq!(
            normalize(&Cell::Timestamp(t), 100),
            json!("2026-07-29T12:34:56.000Z")
        );
    }

    #[test]
    fn truncates_an_oversized_string_with_a_byte_count_marker() {
        let got = normalize(&text(&"x".repeat(100)), 10);
        let got = got.as_str().unwrap();
        assert!(got.starts_with("xxxxxxxxxx"), "{got}");
        assert!(!got.starts_with("xxxxxxxxxxx"), "{got}");
        assert!(got.contains("[truncated, 100 bytes total]"), "{got}");
    }

    #[test]
    fn never_splits_a_multibyte_character_at_the_cap_boundary() {
        // "é" is 2 bytes, so a 5-byte cap lands mid-character.
        let got = normalize(&text(&"é".repeat(10)), 5);
        assert_eq!(got, json!("éé... [truncated, 20 bytes total]"));
    }

    #[test]
    fn handles_four_byte_characters_at_the_boundary() {
        let got = normalize(&text(&"🙂".repeat(4)), 6);
        assert_eq!(got, json!("🙂... [truncated, 16 bytes total]"));
    }

    #[test]
    fn treats_the_cap_as_bytes_not_characters() {
        // 10 characters but 20 bytes: a 20-byte cap must not truncate.
        assert_eq!(normalize(&text(&"é".repeat(10)), 20), json!("é".repeat(10)));
    }

    #[test]
    fn a_cap_of_zero_disables_it() {
        let long = "x".repeat(100);
        assert_eq!(normalize(&text(&long), 0), json!(long));
        assert_eq!(
            normalize(&Cell::Bytes(vec![0xab; 100]), 0),
            json!(format!("0x{}", "AB".repeat(100)))
        );
    }

    // Not in normalize.test.ts: this build writes Bytes as hex, where
    // normalize.ts decoded them as lossy UTF-8.

    #[test]
    fn writes_bytes_as_0x_and_upper_case_hex() {
        assert_eq!(
            normalize(&Cell::Bytes(vec![0xde, 0xad, 0xbe, 0xef]), 100),
            json!("0xDEADBEEF")
        );
        assert_eq!(
            normalize(&Cell::Bytes(b"bytes".to_vec()), 100),
            json!("0x6279746573")
        );
    }

    #[test]
    fn writes_empty_bytes_as_0x() {
        assert_eq!(normalize(&Cell::Bytes(Vec::new()), 100), json!("0x"));
    }

    #[test]
    fn bytes_that_are_not_utf8_keep_every_byte() {
        let bytes = Cell::Bytes(vec![0x61, 0xff, 0xfe, 0x62, 0xe2, 0x82]);
        assert_eq!(normalize(&bytes, 0), json!("0x61FFFE62E282"));
        // Lossy UTF-8 turned both into U+FFFD.
        assert_ne!(
            normalize(&Cell::Bytes(vec![0xff]), 0),
            normalize(&Cell::Bytes(vec![0xfe]), 0)
        );
    }

    #[test]
    fn caps_the_hex_string_of_bytes() {
        let dead_beef = Cell::Bytes(vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            normalize(&dead_beef, 6),
            json!("0xDEAD... [truncated, 10 bytes total]")
        );
        // No marker at exactly the cap.
        assert_eq!(normalize(&dead_beef, 10), json!("0xDEADBEEF"));
        let bytes = Cell::Bytes(vec![0x61, 0xff, 0xfe, 0x62, 0xe2, 0x82]);
        assert_eq!(
            normalize(&bytes, 5),
            json!("0x61F... [truncated, 14 bytes total]")
        );
    }

    #[test]
    fn json_values_and_lists_are_not_capped() {
        let parsed = json!({"k": "x".repeat(20)});
        assert_eq!(normalize(&Cell::Json(parsed.clone()), 5), parsed);
        let list = Cell::List(vec![text(&"y".repeat(20)), Cell::Number(1.5)]);
        assert_eq!(normalize(&list, 5), json!(["y".repeat(20), 1.5]));
    }

    #[test]
    fn raw_json_writes_values_as_json_stringify_does() {
        assert_eq!(
            raw_json(&Cell::Bytes(b"hi".to_vec())),
            json!({"type": "Buffer", "data": [104, 105]})
        );
        let list = Cell::List(vec![
            Cell::Null,
            text("a"),
            Cell::Bytes(vec![0xff, 0x41]),
            Cell::Timestamp(DateTime::from_timestamp_millis(0).unwrap()),
            Cell::List(vec![Cell::Number(1.0), Cell::Number(f64::NAN)]),
        ]);
        // JSON.stringify([null, "a", Buffer.from([0xff, 0x41]), new Date(0), [1, NaN]], null, 2)
        assert_eq!(
            stringify_pretty(&raw_json(&list)),
            "[\n  null,\n  \"a\",\n  {\n    \"type\": \"Buffer\",\n    \"data\": [\n      255,\n      65\n    ]\n  },\n  \"1970-01-01T00:00:00.000Z\",\n  [\n    1,\n    null\n  ]\n]"
        );
        assert_eq!(raw_json(&Cell::Bool(false)), json!(false));
        assert_eq!(raw_json(&Cell::Json(json!([1]))), json!([1]));
    }

    #[test]
    fn truncate_utf8_backs_off_to_a_character_boundary() {
        assert_eq!(truncate_utf8("héllo", 2), "h");
        assert_eq!(truncate_utf8("héllo", 3), "hé");
        assert_eq!(truncate_utf8("héllo", 100), "héllo");
        assert_eq!(truncate_utf8("🙂", 3), "");
        assert_eq!(truncate_utf8("abc", 0), "");
    }

    #[test]
    fn significant_digits_count_from_the_first_to_the_last_non_zero_digit() {
        assert_eq!(significant_digits("0"), 0);
        assert_eq!(significant_digits("-0.000"), 0);
        assert_eq!(significant_digits("1.5"), 2);
        assert_eq!(significant_digits("150000000000000000000"), 2);
        // 1e37
        assert_eq!(significant_digits(&format!("1{}", "0".repeat(37))), 1);
        assert_eq!(significant_digits("100.5"), 4);
        assert_eq!(significant_digits("1.50000000000000000000"), 2);
        assert_eq!(significant_digits("-0.00012345678901234567"), 17);
        assert_eq!(significant_digits("123456789012345"), 15);
        assert_eq!(significant_digits("9007199254740993"), 16);
    }

    #[test]
    fn iso_millis_is_to_iso_string() {
        // Each golden is new Date(...).toISOString() in Node.
        let cases = [
            (
                DateTime::from_timestamp_millis(-1).unwrap(),
                "1969-12-31T23:59:59.999Z",
            ),
            (utc(10000, 1, 1, 0, 0, 0), "+010000-01-01T00:00:00.000Z"),
            (utc(-1, 6, 15, 12, 0, 0), "-000001-06-15T12:00:00.000Z"),
            (utc(0, 1, 1, 0, 0, 0), "0000-01-01T00:00:00.000Z"),
            (utc(9999, 12, 31, 23, 59, 59), "9999-12-31T23:59:59.000Z"),
            (
                DateTime::from_timestamp_millis(1785328496789).unwrap(),
                "2026-07-29T12:34:56.789Z",
            ),
            // Below a millisecond is truncated, toward the past.
            (
                DateTime::from_timestamp(0, 999_999).unwrap(),
                "1970-01-01T00:00:00.000Z",
            ),
            (
                DateTime::from_timestamp(1, 123_987_654).unwrap(),
                "1970-01-01T00:00:01.123Z",
            ),
            (
                DateTime::from_timestamp_nanos(-1),
                "1969-12-31T23:59:59.999Z",
            ),
        ];
        for (t, golden) in cases {
            assert_eq!(iso_millis(&t), golden, "{t:?}");
        }
    }

    #[test]
    fn local_to_utc_in_applies_a_fixed_offset() {
        let minus_five = FixedOffset::west_opt(5 * 3600).unwrap();
        let t = local_to_utc_in(&minus_five, local(2026, 7, 29, 12, 34, 56));
        assert_eq!(iso_millis(&t), "2026-07-29T17:34:56.000Z");
    }

    /// Each golden is TZ=America/New_York node -e 'console.log(new Date(y, m - 1, d, h, mi, s).toISOString())'.
    #[test]
    fn local_to_utc_in_settles_daylight_saving_as_javascript_does() {
        let new_york = chrono_tz::America::New_York;
        let cases = [
            // Skipped by spring-forward: read with the offset before the gap (EST).
            (local(2026, 3, 8, 2, 30, 0), "2026-03-08T07:30:00.000Z"),
            // Repeated by fall-back: the earlier instant (EDT).
            (local(2026, 11, 1, 1, 30, 0), "2026-11-01T05:30:00.000Z"),
            // The wall time fall-back jumps back from: only EST has it.
            (local(2026, 11, 1, 2, 0, 0), "2026-11-01T07:00:00.000Z"),
            (local(2026, 7, 29, 12, 34, 56), "2026-07-29T16:34:56.000Z"),
        ];
        for (ndt, golden) in cases {
            assert_eq!(
                iso_millis(&local_to_utc_in(&new_york, ndt)),
                golden,
                "{ndt}"
            );
        }
    }

    /// Set in the child processes that
    /// [`local_to_utc_reads_the_process_time_zone_as_javascript_does`] starts
    /// with TZ set: a running test cannot safely change its own time zone.
    const LOCAL_TZ_CHILD: &str = "DB_MCP_TEST_LOCAL_TZ_CHILD";

    /// local_to_utc through chrono::Local itself, which orders an ambiguous
    /// time's two instants by offset rather than by time, unlike chrono_tz.
    /// Each golden is TZ=<zone> node -e 'console.log(new Date(y, m - 1, d, h, mi, s).toISOString())'.
    #[test]
    fn local_to_utc_reads_the_process_time_zone_as_javascript_does() {
        if std::env::var_os(LOCAL_TZ_CHILD).is_some() {
            let zone = std::env::var("TZ").unwrap();
            let cases = match zone.as_str() {
                "America/New_York" => vec![
                    // Repeated by fall-back: the earlier instant (EDT).
                    (local(2026, 11, 1, 1, 30, 0), "2026-11-01T05:30:00.000Z"),
                    (local(2026, 11, 1, 1, 0, 0), "2026-11-01T05:00:00.000Z"),
                    (local(2026, 11, 1, 1, 59, 59), "2026-11-01T05:59:59.000Z"),
                    // The wall time fall-back jumps back from, and its first
                    // second, which chrono reports as ambiguous: only EST has
                    // them.
                    (local(2026, 11, 1, 2, 0, 0), "2026-11-01T07:00:00.000Z"),
                    (
                        local(2026, 11, 1, 2, 0, 0) + TimeDelta::milliseconds(999),
                        "2026-11-01T07:00:00.999Z",
                    ),
                    (local(2026, 11, 1, 2, 0, 1), "2026-11-01T07:00:01.000Z"),
                    (local(1970, 10, 25, 2, 0, 0), "1970-10-25T07:00:00.000Z"),
                    // Skipped by spring-forward: read with the offset before the gap (EST).
                    (local(2026, 3, 8, 2, 30, 0), "2026-03-08T07:30:00.000Z"),
                    (local(2026, 7, 29, 12, 34, 56), "2026-07-29T16:34:56.000Z"),
                ],
                // A half-hour shift: +11:00 in summer, +10:30 in winter.
                "Australia/Lord_Howe" => vec![
                    (local(2026, 4, 5, 1, 45, 0), "2026-04-04T14:45:00.000Z"),
                    (local(2026, 4, 5, 2, 0, 0), "2026-04-04T15:30:00.000Z"),
                    (local(2026, 10, 4, 2, 15, 0), "2026-10-03T15:45:00.000Z"),
                ],
                "Europe/London" => vec![
                    (local(2026, 10, 25, 1, 30, 0), "2026-10-25T00:30:00.000Z"),
                    (local(2026, 10, 25, 2, 0, 0), "2026-10-25T02:00:00.000Z"),
                    (local(2026, 10, 25, 3, 0, 0), "2026-10-25T03:00:00.000Z"),
                ],
                // Fall-back at midnight, to the evening before.
                "America/Sao_Paulo" => vec![
                    (local(2019, 2, 16, 23, 30, 0), "2019-02-17T01:30:00.000Z"),
                    (local(2019, 2, 17, 0, 0, 0), "2019-02-17T03:00:00.000Z"),
                ],
                // A two-hour shift: +02 in summer, +00 in winter.
                "Antarctica/Troll" => vec![
                    (local(2026, 10, 25, 2, 0, 0), "2026-10-25T00:00:00.000Z"),
                    (local(2026, 10, 25, 3, 0, 0), "2026-10-25T03:00:00.000Z"),
                ],
                other => panic!("no cases for TZ={other}"),
            };
            assert!(
                matches!(
                    Local.from_local_datetime(&cases[0].0),
                    MappedLocalTime::Ambiguous(..)
                ),
                "chrono::Local did not load TZ={zone}"
            );
            for (ndt, golden) in cases {
                assert_eq!(iso_millis(&local_to_utc(ndt)), golden, "TZ={zone} {ndt}");
            }
            return;
        }
        let (_crate, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::local_to_utc_reads_the_process_time_zone_as_javascript_does");
        for zone in [
            "America/New_York",
            "Australia/Lord_Howe",
            "Europe/London",
            "America/Sao_Paulo",
            "Antarctica/Troll",
        ] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--nocapture"])
                .env("TZ", zone)
                .env(LOCAL_TZ_CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "TZ={zone}:\n{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
