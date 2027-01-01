//! Convert driver values to JSON and bound variable-size cell previews.

use std::fmt::Write as _;
use std::io::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::json::{JsonBytes, float_value};

/// A decoded driver value.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    /// Binary data rendered as uppercase hex, including inside lists.
    Bytes(Vec<u8>),
    Timestamp(DateTime<Utc>),
    /// An already-JSON value (parsed json columns, interval objects, point objects).
    Json(Value),
    /// PostgreSQL arrays.
    List(Vec<Cell>),
}

/// The cap applies to the UTF-8 preview, before the byte-count marker.
/// Composite values that fit keep their types. Oversized ones become a
/// marked string preview so the enclosing JSON always stays valid.
pub fn normalize(cell: &Cell, max_cell: usize) -> Value {
    normalize_with_status(cell, max_cell).0
}

/// The flag records an actual preview operation, independent of the contents
/// of a string a database returned.
pub(crate) fn normalize_with_status(cell: &Cell, max_cell: usize) -> (Value, bool) {
    if max_cell == 0 {
        return (raw_json(cell), false);
    }
    let shortened = match cell {
        Cell::Text(s) if s.len() > max_cell => truncated(truncate_utf8(s, max_cell), s.len()),
        Cell::Bytes(bytes) if hex_len(bytes) > max_cell => {
            let prefix = hex(&bytes[..max_cell.saturating_sub(2) / 2]);
            truncated(truncate_utf8(&prefix, max_cell), hex_len(bytes))
        }
        Cell::Json(_) | Cell::List(_) => {
            let mut bytes = JsonBytes {
                limit: max_cell,
                ..Default::default()
            };
            preview(&mut bytes, cell);
            if bytes.len <= max_cell {
                return (raw_json(cell), false);
            }
            // A UTF-8 character may straddle the last retained byte.
            let prefix = std::str::from_utf8(&bytes.prefix)
                .unwrap_or_else(|e| std::str::from_utf8(&bytes.prefix[..e.valid_up_to()]).unwrap());
            truncated(prefix, bytes.len)
        }
        other => return (raw_json(other), false),
    };
    (shortened, true)
}

fn truncated(prefix: &str, total: usize) -> Value {
    Value::String(format!("{prefix}... [truncated, {total} bytes total]"))
}

fn hex_len(bytes: &[u8]) -> usize {
    bytes.len().saturating_mul(2).saturating_add(2)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(hex_len(bytes));
    out.push_str("0x");
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02X}");
    }
    out
}

/// Stream the list representation without cloning large strings, arrays
/// or documents. Hex digits need no escaping; count the omitted digits
/// without allocating or formatting the rest of a BLOB.
fn preview(out: &mut JsonBytes, cell: &Cell) {
    match cell {
        Cell::List(items) => {
            out.write_all(b"[").unwrap();
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",").unwrap();
                }
                preview(out, item);
            }
            out.write_all(b"]").unwrap();
        }
        Cell::Bytes(bytes) => {
            let n = bytes
                .len()
                .min(out.limit.saturating_sub(out.len).div_ceil(2));
            serde_json::to_writer(&mut *out, &hex(&bytes[..n])).unwrap();
            out.len = out.len.saturating_add((bytes.len() - n).saturating_mul(2));
        }
        Cell::Text(text) => serde_json::to_writer(out, text).unwrap(),
        Cell::Json(value) => serde_json::to_writer(out, value).unwrap(),
        other => serde_json::to_writer(out, &raw_json(other)).unwrap(),
    }
}

/// Convert an uncapped cell (also used by adapters building JSON values).
pub fn raw_json(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Number(x) => float_value(*x),
        Cell::Text(s) => Value::String(s.clone()),
        Cell::Bytes(bytes) => Value::String(hex(bytes)),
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

/// UTC timestamp with millisecond precision.
pub fn iso_millis(t: &DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }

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
        let t = DateTime::from_timestamp(1_785_328_496, 123_987_654).unwrap();
        assert_eq!(
            normalize(&Cell::Timestamp(t), 100),
            json!("2026-07-29T12:34:56.123Z")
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
            json!("0x61... [truncated, 14 bytes total]")
        );
    }

    #[test]
    fn json_and_lists_share_one_preview_budget_per_cell() {
        let parsed = json!({"k": "🙂\"\n".repeat(20)});
        let list = Cell::List(vec![
            Cell::Json(parsed.clone()),
            Cell::List(vec![text("more")]),
        ]);
        for cell in [Cell::Json(parsed), list] {
            let raw = raw_json(&cell);
            let encoded = raw.to_string();
            assert_eq!(normalize(&cell, encoded.len()), raw);
            assert_eq!(normalize(&cell, 0), raw);
            let cap = encoded.find('🙂').unwrap() + 1;
            let got = normalize(&cell, cap);
            assert_eq!(
                got,
                format!(
                    "{}... [truncated, {} bytes total]",
                    &encoded[..cap - 1],
                    encoded.len()
                )
            );
            assert_eq!(
                serde_json::from_str::<Value>(&got.to_string()).unwrap(),
                got
            );
        }
    }

    #[test]
    fn large_binary_previews_count_the_unformatted_tail_even_inside_lists() {
        let blob = Cell::Bytes(vec![0xab; 1_000_000]);
        assert_eq!(
            normalize(&blob, 6),
            "0xABAB... [truncated, 2000002 bytes total]"
        );
        let list = Cell::List(vec![blob, Cell::Bool(true)]);
        assert_eq!(
            normalize(&list, 8),
            "[\"0xABAB... [truncated, 2000011 bytes total]"
        );
    }

    #[test]
    fn raw_json_normalizes_nested_values() {
        assert_eq!(raw_json(&Cell::Bytes(b"hi".to_vec())), json!("0x6869"));
        let list = Cell::List(vec![
            Cell::Null,
            text("a"),
            Cell::Bytes(vec![0xff, 0x41]),
            Cell::Timestamp(DateTime::from_timestamp_millis(0).unwrap()),
            Cell::List(vec![Cell::Number(1.0), Cell::Number(f64::NAN)]),
        ]);
        assert_eq!(
            raw_json(&list),
            json!([null, "a", "0xFF41", "1970-01-01T00:00:00.000Z", [1, "NaN"]])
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
}
