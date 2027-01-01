//! Connection-string assembly and parsing for the three supported drivers.
//!
//! DSNs stored in the macOS Keychain follow a stable URL format compatible
//! across releases:
//!
//! ```text
//! postgres://user:pass@host:5432/db
//! sqlserver://user:pass@host:1433?database=db
//! oracle://user:pass@host:1521/service
//! oracle://user:pass@host:1521/?SID=ORCL
//! ```

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{Result, bail};
use percent_encoding::percent_decode_str;
use url::Url;

use crate::drivers::{DriverInfo, SqlDriver, resolve_driver};

/// The discrete fields a DSN is assembled from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DsnFields {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// Database name; for Oracle, the service name. Empty when unset.
    pub database: String,
    /// Oracle only, mutually exclusive with `database`. Empty when unset.
    pub oracle_sid: String,
}

/// A DSN taken apart into the pieces a driver's config needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DsnParts {
    pub user: String,
    pub password: String,
    pub host: String,
    /// 0 when the DSN names no port.
    pub port: u16,
    /// Database name; for Oracle, the service name. Empty when connecting by SID.
    pub database: String,
    /// Oracle only. Empty unless the DSN carries `?SID=`.
    pub oracle_sid: String,
    /// Query-string options with lower-cased keys; the last occurrence wins.
    pub options: HashMap<String, String>,
}

/// Trims Unicode whitespace and leading/trailing byte order marks.
fn trim_dsn(s: &str) -> &str {
    s.trim().trim_matches('\u{feff}').trim()
}

// --- RFC 3986 / driver-compatible escaping ---------------------------------
//
// Escaping applies to UTF-8 bytes and emits uppercase hex, matching previously
// stored Keychain DSNs byte-for-byte.

/// Characters no context escapes, besides ASCII letters and digits.
const UNRESERVED: &[u8] = b"-_.~";

fn escape_with(s: &str, allowed: &[u8], space_as_plus: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || UNRESERVED.contains(&byte) || allowed.contains(&byte) {
            out.push(char::from(byte));
        } else if space_as_plus && byte == b' ' {
            out.push('+');
        } else {
            // Writing into a String cannot fail.
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Userinfo escaping: escapes '@', '/', '?' and ':' from the reserved set.
fn escape_userinfo(s: &str) -> String {
    escape_with(s, b"$&+,;=", false)
}

/// Path escaping: escapes '?' while keeping path punctuation.
fn escape_path(s: &str) -> String {
    escape_with(s, b"$&+,/:;=@", false)
}

/// Path-segment escaping (used by Oracle URLs): escapes '/', ';', ',' and '?'.
fn escape_path_segment(s: &str) -> String {
    escape_with(s, b"$&+:=@", false)
}

/// Query-parameter escaping: everything but unreserved, space becomes '+'.
fn escape_query(s: &str) -> String {
    escape_with(s, b"", true)
}

/// Formats `host` with an optional `:port`, bracketing bare IPv6 literals.
fn format_authority(host: &str, port: u16) -> String {
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    if port == 0 {
        host_part
    } else {
        format!("{host_part}:{port}")
    }
}

/// Appends query-string pairs onto `url`, using `?` before the first pair and
/// `&` before subsequent pairs.
fn append_query_options(url: &mut String, has_query: bool, options: &[(String, String)]) {
    let mut first = !has_query;
    for (k, v) in options {
        if k.is_empty() {
            continue;
        }
        url.push(if first { '?' } else { '&' });
        first = false;
        url.push_str(&escape_query(k));
        url.push('=');
        url.push_str(&escape_query(v));
    }
}

// --- build ---------------------------------------------------------------

/// Assembles a driver-native connection string from discrete fields. Used when
/// DB_DSN / DB_DSN_CMD are not set.
pub fn build_dsn(driver: SqlDriver, f: &DsnFields) -> Result<String> {
    build_dsn_with_options(driver, f, &[])
}

/// Assembles a driver-native connection string from discrete fields plus
/// query-string options (such as TLS settings, SQL Server instance names, or
/// preserved custom options).
pub fn build_dsn_with_options(
    driver: SqlDriver,
    f: &DsnFields,
    options: &[(String, String)],
) -> Result<String> {
    let authority = format_authority(&f.host, f.port);
    let userinfo = format!(
        "{}:{}",
        escape_userinfo(&f.user),
        escape_userinfo(&f.password)
    );

    match driver {
        SqlDriver::Pgx => {
            if f.database.is_empty() {
                bail!("DB_NAME is required for postgres");
            }
            let mut url = format!(
                "postgres://{userinfo}@{authority}/{}",
                escape_path(&f.database)
            );
            append_query_options(&mut url, false, options);
            Ok(url)
        }
        SqlDriver::SqlServer => {
            if f.database.is_empty() {
                bail!("DB_NAME is required for sqlserver");
            }
            let mut url = format!(
                "sqlserver://{userinfo}@{authority}?database={}",
                escape_query(&f.database)
            );
            let extra: Vec<(String, String)> = options
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("database"))
                .cloned()
                .collect();
            append_query_options(&mut url, true, &extra);
            Ok(url)
        }
        SqlDriver::Oracle => {
            let ora_user = escape_path_segment(&f.user);
            let ora_pass = escape_path_segment(&f.password);
            let extra: Vec<(String, String)> = options
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("sid"))
                .cloned()
                .collect();
            if !f.oracle_sid.is_empty() {
                let mut url = format!(
                    "oracle://{ora_user}:{ora_pass}@{authority}/?SID={}",
                    escape_query(&f.oracle_sid)
                );
                append_query_options(&mut url, true, &extra);
                return Ok(url);
            }
            if f.database.is_empty() {
                bail!("oracle requires DB_NAME (service name) or DB_ORACLE_SID");
            }
            let mut url = format!(
                "oracle://{ora_user}:{ora_pass}@{authority}/{}",
                escape_path_segment(&f.database)
            );
            append_query_options(&mut url, false, &extra);
            Ok(url)
        }
    }
}

// --- parse ---------------------------------------------------------------

/// Takes a stored DSN apart. The drivers need the pieces separately, and
/// CLI probes report the target without ever printing the secret.
///
/// Parsing follows the WHATWG URL rules, so a bare '@' in a password (which
/// Oracle path-segment escaping leaves alone) is handled: the last '@' ends
/// the userinfo.
pub fn parse_dsn(driver: SqlDriver, dsn: &str) -> Result<DsnParts> {
    let Ok(u) = Url::parse(trim_dsn(dsn)) else {
        bail!("could not parse the connection string as a URL");
    };

    let mut options = HashMap::new();
    for (k, v) in u.query_pairs() {
        options.insert(k.to_lowercase(), v.into_owned());
    }

    // The path is "/name" for postgres and oracle service connections, and
    // empty (or "/") when the target rides in the query string instead.
    let path = u.path();
    let path_name = safe_decode(path.strip_prefix('/').unwrap_or(path));

    let mut parts = DsnParts {
        user: safe_decode(u.username()),
        password: safe_decode(u.password().unwrap_or("")),
        host: safe_decode(u.host_str().unwrap_or("")),
        port: u.port().unwrap_or(0),
        options,
        ..Default::default()
    };

    match driver {
        SqlDriver::Pgx => parts.database = path_name,
        SqlDriver::SqlServer => {
            parts.database = parts.options.get("database").cloned().unwrap_or(path_name);
        }
        SqlDriver::Oracle => match parts.options.get("sid") {
            Some(sid) if !sid.is_empty() => parts.oracle_sid = sid.clone(),
            _ => parts.database = path_name,
        },
    }
    Ok(parts)
}

/// Returns the DSN's query parameters in their original order and key casing,
/// so `keychain update` can preserve custom options untouched.
pub fn parse_query_options(dsn: &str) -> Result<Vec<(String, String)>> {
    let Ok(u) = Url::parse(trim_dsn(dsn)) else {
        bail!("could not parse the connection string as a URL");
    };
    Ok(u.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect())
}

/// Percent-decodes userinfo, host or path text. A malformed escape or bytes
/// that are not valid UTF-8 leave the text exactly as it was instead of
/// failing: a password may legitimately contain a stray '%' if it was stored
/// without escaping.
fn safe_decode(s: &str) -> String {
    // Every '%' must be followed by two hex digits, or nothing is decoded.
    let well_formed = s.split('%').skip(1).all(|after| {
        after
            .as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    });
    if !well_formed {
        return s.to_owned();
    }
    percent_decode_str(s)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| s.to_owned())
}

/// The connect string a thin Oracle driver expects. A service name uses Easy
/// Connect syntax; a SID has no Easy Connect form and must be given as an
/// embedded connect descriptor.
pub fn oracle_connect_string(parts: &DsnParts) -> String {
    if !parts.oracle_sid.is_empty() {
        return format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST={})(PORT={}))(CONNECT_DATA=(SID={})))",
            parts.host, parts.port, parts.oracle_sid
        );
    }
    format!("{}:{}/{}", parts.host, parts.port, parts.database)
}

/// Infers the driver from a DSN's URL scheme. Every DSN db-mcp stores names its
/// driver up front ("postgres://", "sqlserver://", "oracle://"), so a stored
/// connection can be probed without asking which engine it belongs to.
pub fn driver_from_dsn(dsn: &str) -> Option<DriverInfo> {
    let (scheme, _) = trim_dsn(dsn).split_once("://")?;
    let mut chars = scheme.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let rest_valid = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    if starts_with_letter && rest_valid {
        resolve_driver(scheme)
    } else {
        None
    }
}

/// Extracts the SQL Server named instance from parsed DSN options, matching
/// `mssql_settings` precedence (`instance` wins over `instancename`).
pub fn mssql_instance(parts: &DsnParts) -> Option<&str> {
    if let Some(v) = parts.options.get("instance") {
        return (!v.is_empty()).then_some(v.as_str());
    }
    parts
        .options
        .get("instancename")
        .filter(|v| !v.is_empty())
        .map(String::as_str)
}

/// A human-readable target for CLI output. Never includes the user or password.
pub fn describe_target(parts: &DsnParts) -> String {
    let target = if parts.oracle_sid.is_empty() {
        parts.database.clone()
    } else {
        format!("SID={}", parts.oracle_sid)
    };
    let place = if let Some(instance) = mssql_instance(parts) {
        format!("{}\\{instance}", parts.host)
    } else if parts.port == 0 {
        parts.host.clone()
    } else {
        format!("{}:{}", parts.host, parts.port)
    };
    if target.is_empty() {
        place
    } else {
        format!("{place}/{target}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discrete fields with everything but the database/SID filled in.
    fn fields(host: &str, port: u16, user: &str, password: &str) -> DsnFields {
        DsnFields {
            host: host.into(),
            port,
            user: user.into(),
            password: password.into(),
            ..Default::default()
        }
    }

    fn with_db(mut f: DsnFields, database: &str) -> DsnFields {
        f.database = database.into();
        f
    }

    fn with_sid(mut f: DsnFields, sid: &str) -> DsnFields {
        f.oracle_sid = sid.into();
        f
    }

    fn opts(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn builds_standard_postgres_format() {
        let dsn = build_dsn(SqlDriver::Pgx, &with_db(fields("h", 5432, "u", "p"), "d")).unwrap();
        assert_eq!(dsn, "postgres://u:p@h:5432/d");
    }

    #[test]
    fn builds_standard_sqlserver_format() {
        let f = with_db(fields("h", 1433, "u", "p"), "d");
        let dsn = build_dsn(SqlDriver::SqlServer, &f).unwrap();
        assert_eq!(dsn, "sqlserver://u:p@h:1433?database=d");
    }

    #[test]
    fn builds_oracle_service_and_sid_formats() {
        let svc = with_db(fields("h", 1521, "u", "p"), "svc");
        assert_eq!(
            build_dsn(SqlDriver::Oracle, &svc).unwrap(),
            "oracle://u:p@h:1521/svc"
        );
        let sid = with_sid(fields("h", 1521, "u", "p"), "ORCL");
        assert_eq!(
            build_dsn(SqlDriver::Oracle, &sid).unwrap(),
            "oracle://u:p@h:1521/?SID=ORCL"
        );
    }

    #[test]
    fn builds_dsn_with_tls_instance_and_custom_options() {
        let pg = with_db(fields("db.corp", 5432, "u", "p"), "app");
        assert_eq!(
            build_dsn_with_options(
                SqlDriver::Pgx,
                &pg,
                &opts(&[("sslmode", "require"), ("application_name", "my app")])
            )
            .unwrap(),
            "postgres://u:p@db.corp:5432/app?sslmode=require&application_name=my+app"
        );

        // SQL Server with named instance omits port (port == 0) and avoids duplicating database.
        let ms = with_db(fields("sql.corp", 0, "sa", "p"), "sales");
        assert_eq!(
            build_dsn_with_options(
                SqlDriver::SqlServer,
                &ms,
                &opts(&[
                    ("database", "ignored"),
                    ("instance", "SQLEXPRESS"),
                    ("encrypt", "true"),
                    ("trustservercertificate", "true"),
                    ("appname", "tool"),
                ])
            )
            .unwrap(),
            "sqlserver://sa:p@sql.corp?database=sales&instance=SQLEXPRESS&encrypt=true&trustservercertificate=true&appname=tool"
        );

        let ora = with_sid(fields("ora", 1521, "hr", "p"), "ORCL");
        assert_eq!(
            build_dsn_with_options(
                SqlDriver::Oracle,
                &ora,
                &opts(&[("SID", "ignored"), ("foo", "bar")])
            )
            .unwrap(),
            "oracle://hr:p@ora:1521/?SID=ORCL&foo=bar"
        );
    }

    #[test]
    fn brackets_ipv6_hosts_without_double_bracketing() {
        let f = with_db(fields("::1", 5432, "u", "p"), "d");
        let dsn = build_dsn(SqlDriver::Pgx, &f).unwrap();
        assert_eq!(dsn, "postgres://u:p@[::1]:5432/d");
        let p = parse_dsn(SqlDriver::Pgx, &dsn).unwrap();
        assert_eq!(p.host, "[::1]");
        let rebuilt = build_dsn(
            SqlDriver::Pgx,
            &with_db(fields(&p.host, p.port, &p.user, &p.password), &p.database),
        )
        .unwrap();
        assert_eq!(rebuilt, dsn);
    }

    #[test]
    fn escapes_userinfo_consistently() {
        // '@' ':' '/' '?' are escaped; '$' '&' '+' ',' ';' '=' are not.
        let f = with_db(fields("h", 5432, "us:er", "p@ss/wo?rd"), "d");
        assert_eq!(
            build_dsn(SqlDriver::Pgx, &f).unwrap(),
            "postgres://us%3Aer:p%40ss%2Fwo%3Frd@h:5432/d"
        );

        let f = with_db(fields("h", 5432, "u", "a$b&c+d,e;f=g"), "d");
        assert_eq!(
            build_dsn(SqlDriver::Pgx, &f).unwrap(),
            "postgres://u:a$b&c+d,e;f=g@h:5432/d"
        );

        let f = with_db(fields("h", 5432, "u", "\u{e9}"), "d");
        assert_eq!(
            build_dsn(SqlDriver::Pgx, &f).unwrap(),
            "postgres://u:%C3%A9@h:5432/d"
        );
    }

    #[test]
    fn requires_a_database_name_where_the_driver_needs_one() {
        let err = build_dsn(SqlDriver::Pgx, &fields("h", 5432, "u", "p")).unwrap_err();
        assert!(err.to_string().contains("DB_NAME"), "{err}");
        let err = build_dsn(SqlDriver::Oracle, &fields("h", 1521, "u", "p")).unwrap_err();
        assert!(err.to_string().contains("DB_ORACLE_SID"), "{err}");
    }

    #[test]
    fn parses_stored_dsns_for_all_drivers() {
        let p = parse_dsn(SqlDriver::Pgx, "postgres://u:p@h:5432/d").unwrap();
        assert_eq!(
            (p.user.as_str(), p.password.as_str(), p.host.as_str()),
            ("u", "p", "h")
        );
        assert_eq!((p.port, p.database.as_str()), (5432, "d"));

        let p = parse_dsn(SqlDriver::SqlServer, "sqlserver://u:p@h:1433?database=d").unwrap();
        assert_eq!((p.port, p.database.as_str()), (1433, "d"));

        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@h:1521/svc").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("h", 1521));
        assert_eq!((p.database.as_str(), p.oracle_sid.as_str()), ("svc", ""));

        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@h:1521/?SID=ORCL").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("h", 1521));
        assert_eq!((p.database.as_str(), p.oracle_sid.as_str()), ("", "ORCL"));
    }

    #[test]
    fn parse_query_options_preserves_order_and_case() {
        let pairs = parse_query_options(
            "sqlserver://u:p@h?database=d&TrustServerCertificate=true&appName=my+app",
        )
        .unwrap();
        assert_eq!(
            pairs,
            opts(&[
                ("database", "d"),
                ("TrustServerCertificate", "true"),
                ("appName", "my app"),
            ])
        );
    }

    #[test]
    fn percent_decodes_credentials_and_handles_bare_at_or_malformed_escape() {
        let p = parse_dsn(SqlDriver::Pgx, "postgres://us%3Aer:p%40ss@h:5432/d").unwrap();
        assert_eq!(p.user, "us:er");
        assert_eq!(p.password, "p@ss");

        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@ss@h:1521/svc").unwrap();
        assert_eq!(p.user, "u");
        assert_eq!(p.password, "p@ss");
        assert_eq!(p.host, "h");

        let p = parse_dsn(SqlDriver::Pgx, "postgres://u:50%zz%41@h:5432/d").unwrap();
        assert_eq!(p.password, "50%zz%41");

        let err = parse_dsn(SqlDriver::Pgx, "not a dsn").unwrap_err();
        assert!(err.to_string().contains("could not parse"), "{err}");
    }

    #[test]
    fn survives_build_then_parse() {
        let trips = [
            (
                SqlDriver::Pgx,
                with_db(fields("db.example.com", 5432, "u ser", "p@:s/s?w&d"), "app"),
            ),
            (
                SqlDriver::SqlServer,
                with_db(fields("db", 1433, "sa", "P@ssw0rd!"), "app"),
            ),
            (
                SqlDriver::Oracle,
                with_db(fields("ora", 1521, "hr", "s3cr%t"), "ORCLPDB1"),
            ),
            (
                SqlDriver::Oracle,
                with_sid(fields("ora", 1521, "hr", "s3cret"), "ORCL"),
            ),
        ];
        for (driver, f) in trips {
            let dsn = build_dsn(driver, &f).unwrap();
            let p = parse_dsn(driver, &dsn).unwrap();
            assert_eq!(p.user, f.user, "user via {dsn}");
            assert_eq!(p.password, f.password, "password via {dsn}");
            assert_eq!(p.host, f.host, "host via {dsn}");
            assert_eq!(p.port, f.port, "port via {dsn}");
            assert_eq!(p.database, f.database, "database via {dsn}");
            assert_eq!(p.oracle_sid, f.oracle_sid, "SID via {dsn}");
        }
    }

    #[test]
    fn oracle_connect_string_handles_service_and_sid() {
        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@h:1521/svc").unwrap();
        assert_eq!(oracle_connect_string(&p), "h:1521/svc");

        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@h:1521/?SID=ORCL").unwrap();
        assert_eq!(
            oracle_connect_string(&p),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=h)(PORT=1521))(CONNECT_DATA=(SID=ORCL)))"
        );
    }

    #[test]
    fn describe_target_never_includes_the_password_and_formats_instances() {
        let p = parse_dsn(SqlDriver::Pgx, "postgres://u:sup3rsecret@h:5432/d").unwrap();
        let out = describe_target(&p);
        assert_eq!(out, "h:5432/d");
        assert!(!out.contains("sup3rsecret"));

        let p = parse_dsn(SqlDriver::Oracle, "oracle://u:p@h:1521/?SID=ORCL").unwrap();
        assert_eq!(describe_target(&p), "h:1521/SID=ORCL");

        let p = parse_dsn(
            SqlDriver::SqlServer,
            "sqlserver://sa:sup3rsecret@sql.corp?database=sales&instance=SQLEXPRESS",
        )
        .unwrap();
        let out = describe_target(&p);
        assert_eq!(out, r"sql.corp\SQLEXPRESS/sales");
        assert!(!out.contains("sup3rsecret"));

        // Empty instance falls back to host:port, matching mssql_settings.
        let p = parse_dsn(
            SqlDriver::SqlServer,
            "sqlserver://sa:p@sql.corp:1433?database=sales&instance=&instancename=OTHER",
        )
        .unwrap();
        assert_eq!(describe_target(&p), "sql.corp:1433/sales");
    }

    #[test]
    fn infers_the_driver_from_the_scheme_and_trims_whitespace_and_bom() {
        let pg = driver_from_dsn("  postgres://u:p@h:5432/d").map(|i| i.sql_driver);
        assert_eq!(pg, Some(SqlDriver::Pgx));
        let ora = driver_from_dsn("\u{feff}oracle://u:p@h:1521/svc\u{85}").map(|i| i.sql_driver);
        assert_eq!(ora, Some(SqlDriver::Oracle));
        assert!(driver_from_dsn("mysql://u:p@h/d").is_none());
        assert!(driver_from_dsn("h:5432/d").is_none());

        let p = parse_dsn(SqlDriver::Pgx, "\u{feff}postgres://u:p@h:5432/db\u{85}").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("h", 5432));
        assert_eq!(p.database, "db");
    }
}
