//! Oracle values, column names and connection hints as the TypeScript build
//! produced them: node-oracledb 6 in Thin mode read each value into a
//! JavaScript value and renamed repeated column names, and src/db/oracle.ts
//! added hints to two kinds of error. The Oracle adapter reads values with
//! the oracledb crate and turns them into the same [`Cell`]s here.

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone};
use oracledb::ErrorKind;

use crate::db::normalize::{Cell, MAX_NUMBER_DIGITS, local_to_utc_in, significant_digits};

/// How a column's values are read, by the oracledb crate's database type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleKind {
    /// [`number_cell`] of the NUMBER's decimal text: a number, or the exact
    /// text past 15 significant digits.
    Number,
    /// A float32 widened to a JavaScript number.
    BinaryFloat,
    BinaryDouble,
    /// A string (CLOBs too: oracle.ts fetched them as strings).
    Text,
    /// A Date from fields in local time: [`local_date_cell`].
    LocalDate,
    /// A Date from fields already in UTC: [`utc_date_cell`].
    UtcDate,
    /// A Buffer.
    Bytes,
    Boolean,
    /// A parsed JSON value.
    Json,
    /// A type the adapter does not read, with the name it was given.
    Unsupported(String),
}

/// The kind of a column by its `DbType::name()`: NUMBER and BINARY_INTEGER
/// are numbers; BINARY_FLOAT and BINARY_DOUBLE their own kinds; the
/// character types, LONG, CLOB, NCLOB, ROWID, UROWID and XMLTYPE text;
/// DATE and TIMESTAMP local dates (node-oracledb read them as local time);
/// TIMESTAMP WITH (LOCAL) TIME ZONE UTC dates; RAW, LONG RAW and BLOB bytes;
/// BOOLEAN and JSON their own kinds. Anything else (intervals, VECTOR,
/// objects, cursors, BFILE) is unsupported.
pub fn kind_of(db_type_name: &str) -> OracleKind {
    match db_type_name {
        "DB_TYPE_NUMBER" | "DB_TYPE_BINARY_INTEGER" => OracleKind::Number,
        "DB_TYPE_BINARY_FLOAT" => OracleKind::BinaryFloat,
        "DB_TYPE_BINARY_DOUBLE" => OracleKind::BinaryDouble,
        "DB_TYPE_VARCHAR"
        | "DB_TYPE_NVARCHAR"
        | "DB_TYPE_CHAR"
        | "DB_TYPE_NCHAR"
        | "DB_TYPE_LONG"
        | "DB_TYPE_LONG_NVARCHAR"
        | "DB_TYPE_CLOB"
        | "DB_TYPE_NCLOB"
        | "DB_TYPE_ROWID"
        | "DB_TYPE_UROWID"
        | "DB_TYPE_XMLTYPE" => OracleKind::Text,
        "DB_TYPE_DATE" | "DB_TYPE_TIMESTAMP" => OracleKind::LocalDate,
        "DB_TYPE_TIMESTAMP_TZ" | "DB_TYPE_TIMESTAMP_LTZ" => OracleKind::UtcDate,
        "DB_TYPE_RAW" | "DB_TYPE_LONG_RAW" | "DB_TYPE_BLOB" => OracleKind::Bytes,
        "DB_TYPE_BOOLEAN" => OracleKind::Boolean,
        "DB_TYPE_JSON" => OracleKind::Json,
        other => OracleKind::Unsupported(other.to_owned()),
    }
}

/// A NUMBER column value: [`parse_float_cell`] of its decimal text (the
/// crate's `OracleNumber` display, never an exponent), unless the text
/// has more than [`MAX_NUMBER_DIGITS`] significant digits. Then the
/// text itself, which a double would round: a numeric(19,0) ID past 2^53
/// keeps every digit. Negative infinity (a minus sign and zeros) has no
/// significant digits and positive infinity (a 1 and zeros) has one, so
/// both still read as numbers.
pub fn number_cell(text: &str) -> Cell {
    if significant_digits(text) > MAX_NUMBER_DIGITS {
        return Cell::Text(text.to_owned());
    }
    parse_float_cell(text)
}

/// A NUMBER as node-oracledb returned it: parseFloat of its decimal text
/// (the crate's `OracleNumber` display). Text that is not a decimal number
/// stays text. Numbers inside JSON documents still read this way, as
/// Postgres json/jsonb numbers do.
///
/// NUMBER's negative infinity, which node-oracledb read as "-1e126", is
/// printed by the crate as a minus sign and zeros, read here as -1e126 too.
pub fn parse_float_cell(text: &str) -> Cell {
    if let Some(zeros) = text.strip_prefix('-')
        && !zeros.is_empty()
        && zeros.bytes().all(|b| b == b'0')
    {
        return Cell::Number(-1e126);
    }
    let decimal = text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'));
    match text.parse::<f64>() {
        Ok(x) if decimal => Cell::Number(x),
        _ => Cell::Text(text.to_owned()),
    }
}

/// A DATE or TIMESTAMP from its fields, as node-oracledb built it:
/// `new Date(year, month - 1, day, hour, minute, second, ms)` in the
/// process's local time zone, the nanoseconds floored to milliseconds.
pub fn local_date_cell(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
) -> Cell {
    local_date_cell_in(
        &chrono::Local,
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
    )
}

/// [`local_date_cell`] in the time zone `tz`.
#[expect(
    clippy::too_many_arguments,
    reason = "local_date_cell's fields and the time zone"
)]
pub(crate) fn local_date_cell_in<Tz: TimeZone>(
    tz: &Tz,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
) -> Cell {
    js_date_fields(year, month, day, hour, minute, second, nanos)
        .filter(|local| inside_chrono(local.year()))
        .map_or(Cell::Null, |local| {
            Cell::Timestamp(local_to_utc_in(tz, local))
        })
}

/// A TIMESTAMP WITH TIME ZONE or WITH LOCAL TIME ZONE from its fields, which
/// are already in UTC, as node-oracledb built it: `Date.UTC(year, month - 1,
/// day, hour, minute, second, ms)`, the nanoseconds floored to milliseconds.
pub fn utc_date_cell(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
) -> Cell {
    js_date_fields(year, month, day, hour, minute, second, nanos)
        .map_or(Cell::Null, |utc| Cell::Timestamp(utc.and_utc()))
}

/// The wall time JavaScript's Date constructor and Date.UTC make of these
/// fields: a year 0..=99 is 1900 + year, a month past December carries into
/// the year, and the day, time and milliseconds count on from the first of
/// the month. None only outside chrono's range of years, which Oracle's
/// (-4712..=9999, an i16 in the crate) never reaches.
fn js_date_fields(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
) -> Option<NaiveDateTime> {
    let year = if (0..=99).contains(&year) {
        year + 1900
    } else {
        year
    };
    let month0 = i64::from(month) - 1;
    let first = NaiveDate::from_ymd_opt(
        i32::try_from(i64::from(year) + month0.div_euclid(12)).ok()?,
        u32::try_from(month0.rem_euclid(12)).ok()? + 1,
        1,
    )?;
    let millis = (i64::from(day) - 1) * 86_400_000
        + i64::from(hour) * 3_600_000
        + i64::from(minute) * 60_000
        + i64::from(second) * 1_000
        + i64::from(nanos / 1_000_000);
    first
        .and_time(NaiveTime::MIN)
        .checked_add_signed(TimeDelta::try_milliseconds(millis)?)
}

/// Whether a local time in `year` is far enough inside chrono's range for
/// the time zone offset arithmetic to stay in it.
fn inside_chrono(year: i32) -> bool {
    year > NaiveDate::MIN.year() && year < NaiveDate::MAX.year()
}

/// Column names as node-oracledb renamed them (impl/resultset.js): the
/// first column with a name keeps it; a later one becomes NAME_1, NAME_2, ...
/// with the first number whose name no column has, nor any earlier renamed
/// one.
pub fn unique_column_names(names: &[String]) -> Vec<String> {
    let mut taken: HashMap<String, usize> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        taken.entry(name.clone()).or_insert(i);
    }
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            if taken.get(name) == Some(&i) {
                return name.clone();
            }
            let mut renamed = name.clone();
            let mut seq = 0;
            while taken.contains_key(&renamed) {
                seq += 1;
                renamed = format!("{name}_{seq}");
            }
            taken.insert(renamed.clone(), i);
            renamed
        })
        .collect()
}

/// oracleConnectHint: explains the two Thin-mode connection failures that
/// look like a bad password but are not. `verifier_unsupported` (see
/// [`is_verifier_unsupported`]) stands for node-oracledb's NJS-116: the
/// account has only the legacy 10G password verifier. Otherwise a message
/// with ORA-28040 gets the protocol hint, and any other comes back as is.
pub fn connect_hint(message: &str, verifier_unsupported: bool) -> String {
    if verifier_unsupported {
        return format!(
            "{message} (this account has only the legacy 10G password verifier, which Thin mode cannot use; \
             a DBA can refresh it by resetting the password with SQLNET.ALLOWED_LOGON_VERSION_SERVER at 11 or lower — \
             check with: SELECT username, password_versions FROM dba_users WHERE username = '<USER>')"
        );
    }
    if message.contains("ORA-28040") {
        return format!(
            "{message} (the server rejected the authentication protocol; this usually means the account's password \
             verifier and the server's SQLNET.ALLOWED_LOGON_VERSION_SERVER setting do not overlap with what Thin mode offers)"
        );
    }
    message.to_owned()
}

/// Whether the crate refused the account's password verifier, its
/// counterpart of node-oracledb's NJS-116: the error `not implemented:
/// password verifier type 0x...`.
pub fn is_verifier_unsupported(err: &oracledb::Error) -> bool {
    names_unsupported_verifier(err.kind())
}

fn names_unsupported_verifier(kind: &ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotImplemented(feature) if feature.starts_with("password verifier type"))
}

/// oracleExplainHint: a message with ORA-00942 or ORA-02404 gets the
/// PLAN_TABLE hint (also when the missing table is one the statement names,
/// as before); any other comes back as is.
pub fn explain_hint(message: &str) -> String {
    if message.contains("ORA-00942") || message.contains("ORA-02404") {
        return format!(
            "{message} (PLAN_TABLE appears unavailable for this user; a DBA can create it via $ORACLE_HOME/rdbms/admin/utlxplan.sql)"
        );
    }
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use serde_json::json;

    use super::*;
    use crate::db::normalize::{iso_millis, raw_json};
    use crate::json::stringify_pretty;

    #[test]
    fn kind_of_maps_every_database_type() {
        use OracleKind::*;
        let cases = [
            (oracledb::DB_TYPE_NUMBER, Number),
            (oracledb::DB_TYPE_BINARY_INTEGER, Number),
            (oracledb::DB_TYPE_BINARY_FLOAT, BinaryFloat),
            (oracledb::DB_TYPE_BINARY_DOUBLE, BinaryDouble),
            (oracledb::DB_TYPE_VARCHAR, Text),
            (oracledb::DB_TYPE_NVARCHAR, Text),
            (oracledb::DB_TYPE_CHAR, Text),
            (oracledb::DB_TYPE_NCHAR, Text),
            (oracledb::DB_TYPE_LONG, Text),
            (oracledb::DB_TYPE_LONG_NVARCHAR, Text),
            (oracledb::DB_TYPE_CLOB, Text),
            (oracledb::DB_TYPE_NCLOB, Text),
            (oracledb::DB_TYPE_ROWID, Text),
            (oracledb::DB_TYPE_UROWID, Text),
            (oracledb::DB_TYPE_XMLTYPE, Text),
            (oracledb::DB_TYPE_DATE, LocalDate),
            (oracledb::DB_TYPE_TIMESTAMP, LocalDate),
            (oracledb::DB_TYPE_TIMESTAMP_TZ, UtcDate),
            (oracledb::DB_TYPE_TIMESTAMP_LTZ, UtcDate),
            (oracledb::DB_TYPE_RAW, Bytes),
            (oracledb::DB_TYPE_LONG_RAW, Bytes),
            (oracledb::DB_TYPE_BLOB, Bytes),
            (oracledb::DB_TYPE_BOOLEAN, Boolean),
            (oracledb::DB_TYPE_JSON, Json),
        ];
        for (db_type, kind) in cases {
            assert_eq!(kind_of(db_type.name()), kind, "{db_type}");
        }
    }

    #[test]
    fn kind_of_leaves_the_other_types_unsupported_by_name() {
        let unsupported = [
            oracledb::DB_TYPE_INTERVAL_DS,
            oracledb::DB_TYPE_INTERVAL_YM,
            oracledb::DB_TYPE_VECTOR,
            oracledb::DB_TYPE_OBJECT,
            oracledb::DB_TYPE_CURSOR,
            oracledb::DB_TYPE_BFILE,
            oracledb::DB_TYPE_UNKNOWN,
        ];
        for db_type in unsupported {
            assert_eq!(
                kind_of(db_type.name()),
                OracleKind::Unsupported(db_type.name().to_owned())
            );
        }
        assert_eq!(
            kind_of("DB_TYPE_INTERVAL_DS"),
            OracleKind::Unsupported("DB_TYPE_INTERVAL_DS".to_owned())
        );
    }

    #[test]
    fn number_cell_is_parse_float_of_the_decimal_text() {
        assert_eq!(number_cell("1"), Cell::Number(1.0));
        assert_eq!(number_cell("1.5"), Cell::Number(1.5));
        assert_eq!(number_cell("-0.001"), Cell::Number(-0.001));
        assert_eq!(number_cell("0"), Cell::Number(0.0));
        assert_eq!(
            number_cell("12345678901234567890"),
            Cell::Text("12345678901234567890".to_owned())
        );
    }

    #[test]
    fn number_cell_keeps_numbers_past_15_significant_digits_as_text() {
        for text in [
            "9007199254740993",
            "-12345678901234567.5",
            "0.000123456789012345678",
            "99999999999999999999999999999999999999",
        ] {
            assert_eq!(number_cell(text), Cell::Text(text.to_owned()), "{text:?}");
        }
        assert_eq!(
            number_cell("123456789012345"),
            Cell::Number(123_456_789_012_345.0)
        );
        assert_eq!(
            number_cell("1234567890.12345"),
            Cell::Number(1_234_567_890.123_45)
        );
        // Positive infinity, a 1 and 125 zeros, has one significant digit.
        let infinity = format!("1{}", "0".repeat(125));
        assert_eq!(number_cell(&infinity), Cell::Number(1e125));
    }

    #[test]
    fn parse_float_cell_rounds_any_number_of_digits() {
        // parseFloat("12345678901234567890"), written by JSON.stringify.
        let big = parse_float_cell("12345678901234567890");
        assert_eq!(stringify_pretty(&raw_json(&big)), "12345678901234567000");
        assert_eq!(
            parse_float_cell("9007199254740993"),
            Cell::Number(9_007_199_254_740_992.0)
        );
    }

    #[test]
    fn number_cell_reads_the_crates_negative_infinity_as_node_oracledb_did() {
        // NUMBER's negative infinity, a lone 0x00 byte: node-oracledb read
        // "-1e126"; the crate prints a minus sign and 126 zeros.
        let text = format!("-{}", "0".repeat(126));
        assert_eq!(number_cell(&text), Cell::Number(-1e126));
        assert_eq!(stringify_pretty(&raw_json(&number_cell(&text))), "-1e+126");
    }

    #[test]
    fn number_cell_keeps_unparseable_text_as_text() {
        for text in ["", "abc", "inf", "NaN", "1.2.3", "-"] {
            assert_eq!(number_cell(text), Cell::Text(text.to_owned()), "{text:?}");
        }
    }

    fn timestamp(cell: Cell) -> String {
        match cell {
            Cell::Timestamp(t) => iso_millis(&t),
            other => panic!("not a timestamp: {other:?}"),
        }
    }

    #[test]
    fn local_date_cell_reads_the_fields_as_local_time() {
        let minus_five = FixedOffset::west_opt(5 * 3600).unwrap();
        // new Date(2026, 6, 29, 12, 34, 56, 789) at UTC-5; the nanoseconds
        // floor to milliseconds.
        assert_eq!(
            timestamp(local_date_cell_in(
                &minus_five,
                2026,
                7,
                29,
                12,
                34,
                56,
                789_123_456
            )),
            "2026-07-29T17:34:56.789Z"
        );
        assert_eq!(
            timestamp(local_date_cell_in(
                &minus_five,
                2026,
                12,
                31,
                23,
                59,
                59,
                999_999_999
            )),
            "2027-01-01T04:59:59.999Z"
        );
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(
            timestamp(local_date_cell_in(&plus_two, 2026, 1, 1, 0, 0, 0, 0)),
            "2025-12-31T22:00:00.000Z"
        );
    }

    #[test]
    fn local_date_cell_uses_the_process_time_zone() {
        assert_eq!(
            local_date_cell(2026, 7, 29, 12, 34, 56, 789_123_456),
            local_date_cell_in(&chrono::Local, 2026, 7, 29, 12, 34, 56, 789_123_456)
        );
    }

    #[test]
    fn utc_date_cell_reads_the_fields_as_utc() {
        assert_eq!(
            timestamp(utc_date_cell(2026, 7, 29, 12, 34, 56, 789_123_456)),
            "2026-07-29T12:34:56.789Z"
        );
        assert_eq!(
            timestamp(utc_date_cell(-4712, 1, 1, 0, 0, 0, 0)),
            "-004712-01-01T00:00:00.000Z"
        );
        assert_eq!(
            timestamp(utc_date_cell(9999, 12, 31, 23, 59, 59, 999_999_999)),
            "9999-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn years_0_to_99_read_as_1900_to_1999_as_new_date_did() {
        // new Date(50, 0, 1) and Date.UTC(50, 0, 1) are in 1950.
        assert_eq!(
            timestamp(utc_date_cell(50, 1, 1, 0, 0, 0, 0)),
            "1950-01-01T00:00:00.000Z"
        );
        assert_eq!(
            timestamp(utc_date_cell(99, 12, 31, 0, 0, 0, 0)),
            "1999-12-31T00:00:00.000Z"
        );
        assert_eq!(
            timestamp(utc_date_cell(100, 3, 1, 0, 0, 0, 0)),
            "0100-03-01T00:00:00.000Z"
        );
        let minus_five = FixedOffset::west_opt(5 * 3600).unwrap();
        assert_eq!(
            timestamp(local_date_cell_in(&minus_five, 1, 1, 1, 0, 0, 0, 0)),
            "1901-01-01T05:00:00.000Z"
        );
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn unique_column_names_renames_repeats_as_node_oracledb_did() {
        // Each golden is node-oracledb 6's renaming loop (impl/resultset.js).
        let cases: [(&[&str], &[&str]); 5] = [
            (&["A", "B"], &["A", "B"]),
            (&["X", "X"], &["X", "X_1"]),
            (&["A", "A", "A_1", "A"], &["A", "A_2", "A_1", "A_3"]),
            (&["A", "A_1", "A_1", "A"], &["A", "A_1", "A_1_1", "A_2"]),
            (&[], &[]),
        ];
        for (given, golden) in cases {
            assert_eq!(
                unique_column_names(&names(given)),
                names(golden),
                "{given:?}"
            );
        }
    }

    #[test]
    fn connect_hint_explains_the_legacy_10g_verifier() {
        assert_eq!(
            connect_hint("not implemented: password verifier type 0x939", true),
            "not implemented: password verifier type 0x939 (this account has only the legacy 10G password verifier, which Thin mode cannot use; a DBA can refresh it by resetting the password with SQLNET.ALLOWED_LOGON_VERSION_SERVER at 11 or lower — check with: SELECT username, password_versions FROM dba_users WHERE username = '<USER>')"
        );
    }

    #[test]
    fn connect_hint_explains_ora_28040() {
        assert_eq!(
            connect_hint("ORA-28040: No matching authentication protocol", false),
            "ORA-28040: No matching authentication protocol (the server rejected the authentication protocol; this usually means the account's password verifier and the server's SQLNET.ALLOWED_LOGON_VERSION_SERVER setting do not overlap with what Thin mode offers)"
        );
    }

    #[test]
    fn connect_hint_passes_other_errors_through() {
        let message = "ORA-01017: invalid credential or not authorized; logon denied";
        assert_eq!(connect_hint(message, false), message);
        assert_eq!(connect_hint("", false), "");
    }

    #[test]
    fn the_verifier_hint_comes_before_the_protocol_hint() {
        let hinted = connect_hint("ORA-28040", true);
        assert!(hinted.contains("legacy 10G password verifier"), "{hinted}");
        assert!(
            !hinted.contains("rejected the authentication protocol"),
            "{hinted}"
        );
    }

    #[test]
    fn an_unsupported_password_verifier_is_recognised() {
        assert!(names_unsupported_verifier(&ErrorKind::NotImplemented(
            "password verifier type 0x939".to_owned()
        )));
        assert!(!names_unsupported_verifier(&ErrorKind::NotImplemented(
            "closing a result set".to_owned()
        )));
        assert!(!names_unsupported_verifier(&ErrorKind::OutOfRange(
            "password verifier type 0x939".to_owned()
        )));
        let io = oracledb::Error::from(std::io::Error::other("password verifier type 0x939"));
        assert!(!is_verifier_unsupported(&io));
    }

    #[test]
    fn explain_hint_explains_a_missing_plan_table() {
        let hint = " (PLAN_TABLE appears unavailable for this user; a DBA can create it via $ORACLE_HOME/rdbms/admin/utlxplan.sql)";
        for message in [
            "ORA-00942: table or view \"SMOKE\".\"PLAN_TABLE\" does not exist",
            "ORA-02404: specified plan table not found",
        ] {
            assert_eq!(explain_hint(message), format!("{message}{hint}"));
        }
    }

    #[test]
    fn explain_hint_passes_other_errors_through() {
        let message = "ORA-00904: \"NOPE\": invalid identifier";
        assert_eq!(explain_hint(message), message);
    }

    #[test]
    fn number_cells_serialise_as_numbers() {
        assert_eq!(raw_json(&number_cell("1.5")), json!(1.5));
    }
}
