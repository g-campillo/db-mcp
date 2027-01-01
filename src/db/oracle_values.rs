//! Oracle value conversion and connection hints.

use oracledb::{ErrorKind, OracleTimestamp};

use crate::db::normalize::Cell;
use crate::json::needs_string;

/// How a column's values are read, by the oracledb crate's database type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleKind {
    /// Exact decimal text for unsafe integers and high-precision decimals.
    Number,
    /// A single-precision binary float.
    BinaryFloat,
    BinaryDouble,
    /// Character data, including CLOBs.
    Text,
    /// DATE or TIMESTAMP, with the zone flag supplied by the driver.
    Timestamp,
    /// Binary data, including BLOBs.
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
/// DATE and TIMESTAMP wall times; TIMESTAMP WITH (LOCAL) TIME ZONE UTC
/// instants; RAW, LONG RAW and BLOB bytes;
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
        "DB_TYPE_DATE" | "DB_TYPE_TIMESTAMP" | "DB_TYPE_TIMESTAMP_TZ" | "DB_TYPE_TIMESTAMP_LTZ" => {
            OracleKind::Timestamp
        }
        "DB_TYPE_RAW" | "DB_TYPE_LONG_RAW" | "DB_TYPE_BLOB" => OracleKind::Bytes,
        "DB_TYPE_BOOLEAN" => OracleKind::Boolean,
        "DB_TYPE_JSON" => OracleKind::Json,
        other => OracleKind::Unsupported(other.to_owned()),
    }
}

/// Check the driver's exact decimal representation before any float conversion.
/// A large integer with trailing zeros can have very few significant digits.
pub fn number_cell(text: &str) -> Cell {
    // Oracle's negative infinity sentinel has an empty mantissa. The
    // driver displays it as a minus sign followed by 126 zeros.
    if text.len() == 127 && text.starts_with('-') && text[1..].bytes().all(|b| b == b'0') {
        return Cell::Text("-Infinity".into());
    }
    if let Ok(n) = text.parse::<serde_json::Number>()
        && !needs_string(&n)
        && let Some(value) = n.as_f64()
    {
        return Cell::Number(value);
    }
    Cell::Text(text.to_owned())
}

/// The driver's ISO representation preserves all nine fractional digits and
/// appends Z only for UTC values. A plain DATE or TIMESTAMP has no offset;
/// interpreting its fields in the MCP process's time zone would change them.
pub fn timestamp_cell(t: OracleTimestamp) -> Cell {
    Cell::Text(t.to_string())
}

/// Explain legacy verifier and authentication protocol errors in Thin mode.
pub fn connect_hint(message: &str, verifier_unsupported: bool) -> String {
    if verifier_unsupported {
        return format!(
            "{message} (this account has only the legacy 10G password verifier, which Thin mode cannot use; \
             ask a DBA to refresh the account's password verifier using the current database security policy — \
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

/// Whether the driver refused the account's password verifier.
pub fn is_verifier_unsupported(err: &oracledb::Error) -> bool {
    names_unsupported_verifier(err.kind())
}

fn names_unsupported_verifier(kind: &ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotImplemented(feature) if feature.starts_with("password verifier type"))
}

/// ORA-00942 often refers to an object in the user's statement. Only suggest
/// creating PLAN_TABLE if the error actually identifies the plan table.
pub fn explain_hint(message: &str) -> String {
    if message.contains("ORA-02404")
        || (message.contains("ORA-00942")
            && message
                .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$' | '#'))
                .any(|name| name.eq_ignore_ascii_case("PLAN_TABLE")))
    {
        return format!(
            "{message} (PLAN_TABLE appears unavailable for this user; a DBA can create it via $ORACLE_HOME/rdbms/admin/utlxplan.sql)"
        );
    }
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::normalize::raw_json;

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
            (oracledb::DB_TYPE_DATE, Timestamp),
            (oracledb::DB_TYPE_TIMESTAMP, Timestamp),
            (oracledb::DB_TYPE_TIMESTAMP_TZ, Timestamp),
            (oracledb::DB_TYPE_TIMESTAMP_LTZ, Timestamp),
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
    fn safe_numbers_remain_numeric() {
        assert_eq!(number_cell("1"), Cell::Number(1.0));
        assert_eq!(number_cell("1.5"), Cell::Number(1.5));
        assert_eq!(number_cell("-0.001"), Cell::Number(-0.001));
        assert_eq!(number_cell("0"), Cell::Number(0.0));
        assert_eq!(
            raw_json(&number_cell("9007199254740991")),
            json!(9_007_199_254_740_991i64)
        );
    }

    #[test]
    fn unsafe_integers_and_high_precision_decimals_keep_their_exact_digits() {
        for text in [
            "9007199254740992",
            "9007199254740993",
            "-9007199254740992",
            "123456789123456000",
            "-123456789123456000",
            "123456789123456000.00",
            "10000000000000000",
            "12345678901234567890",
            "-12345678901234567.5",
            "0.000123456789012345678",
            "99999999999999999999999999999999999999",
        ] {
            assert_eq!(number_cell(text), Cell::Text(text.to_owned()), "{text:?}");
            assert_eq!(raw_json(&number_cell(text)), text);
        }
        assert_eq!(
            number_cell("123456789012345"),
            Cell::Number(123_456_789_012_345.0)
        );
        assert_eq!(
            number_cell("1234567890.12345"),
            Cell::Number(1_234_567_890.123_45)
        );
        let large = format!("1{}", "0".repeat(125));
        assert_eq!(number_cell(&large), Cell::Text(large));
    }

    #[test]
    fn negative_infinity_is_distinct_from_zero() {
        let text = format!("-{}", "0".repeat(126));
        assert_eq!(raw_json(&number_cell(&text)), "-Infinity");
        assert_eq!(number_cell("-0"), Cell::Number(0.0));
    }

    #[test]
    fn number_cell_keeps_unparseable_text_as_text() {
        for text in ["", "abc", "inf", "NaN", "1.2.3", "-"] {
            assert_eq!(number_cell(text), Cell::Text(text.to_owned()), "{text:?}");
        }
    }

    #[test]
    fn timestamps_keep_wall_time_early_years_and_nanoseconds() {
        for (t, expected) in [
            (OracleTimestamp::new_date(1, 1, 1), "0001-01-01T00:00:00"),
            (
                OracleTimestamp::new_timestamp(2026, 3, 8, 2, 30, 0, 1),
                "2026-03-08T02:30:00.000000001",
            ),
            (
                OracleTimestamp::new_utc_timestamp(99, 12, 31, 23, 59, 59, 999_999_999),
                "0099-12-31T23:59:59.999999999Z",
            ),
            (
                OracleTimestamp::new_utc_timestamp(-4712, 1, 1, 0, 0, 0, 0),
                "-4712-01-01T00:00:00Z",
            ),
        ] {
            assert_eq!(raw_json(&timestamp_cell(t)), json!(expected));
        }
    }

    #[test]
    fn connect_hint_explains_the_legacy_10g_verifier() {
        assert_eq!(
            connect_hint("not implemented: password verifier type 0x939", true),
            "not implemented: password verifier type 0x939 (this account has only the legacy 10G password verifier, which Thin mode cannot use; ask a DBA to refresh the account's password verifier using the current database security policy — check with: SELECT username, password_versions FROM dba_users WHERE username = '<USER>')"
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
        for message in [
            "ORA-00904: \"NOPE\": invalid identifier",
            "ORA-00942: table or view does not exist",
            "ORA-00942: table or view \"SMOKE\".\"OTHER_PLAN_TABLE\" does not exist",
        ] {
            assert_eq!(explain_hint(message), message);
        }
    }

    #[test]
    fn number_cells_serialise_as_numbers() {
        assert_eq!(raw_json(&number_cell("1.5")), json!(1.5));
    }
}
