//! Connection tests: open a connection, run the adapter's probe and report
//! what happened. The DSN and credentials are never echoed, only the host
//! (or SQL Server instance) and database it points at.

use std::time::{Duration, Instant};

use super::logger::Console;
use crate::config::ResolvedConfig;
use crate::db::open_adapter;
use crate::drivers::{DriverInfo, SqlDriver};
use crate::dsn::{describe_target, parse_dsn};
use crate::errors::error_message;
use crate::permissions::parse_perms;

/// What a connection test found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub ok: bool,
    pub driver: String,
    /// `host:port/database` (or `host\instance/database`); never contains credentials.
    pub target: String,
    /// The server's version banner, when the connection succeeded.
    pub version: Option<String>,
    pub elapsed_ms: u128,
    pub error: Option<String>,
}

/// The target shown for a DSN that does not parse.
const UNPARSEABLE: &str = "(unparseable connection string)";

/// Opens the connection, runs the adapter's probe, and always closes it.
/// Never echoes the DSN or credentials.
pub async fn probe_connection(cfg: &ResolvedConfig, dsn: &str) -> ProbeResult {
    let target = safe_target(cfg.sql_driver, dsn);
    let started = Instant::now();
    let outcome = tokio::time::timeout(cfg.timeout, async {
        let adapter = open_adapter(cfg, dsn).await?;
        let result = adapter.probe().await;
        adapter.close().await;
        result
    })
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("database probe timed out")));
    let elapsed_ms = started.elapsed().as_millis();
    match outcome {
        Ok(version) => ProbeResult {
            ok: true,
            driver: cfg.display_name.to_owned(),
            target,
            version: Some(version),
            elapsed_ms,
            error: None,
        },
        Err(err) => failed(
            cfg,
            target,
            elapsed_ms,
            sanitize_dsn_from_error(&error_message(&err), dsn),
        ),
    }
}

/// Scrubs any raw DSN or userinfo authority from an error message so secrets
/// cannot leak into CLI output.
pub(crate) fn sanitize_dsn_from_error(message: &str, dsn: &str) -> String {
    let mut out = message.to_owned();
    let trimmed = dsn.trim();
    if !trimmed.is_empty() {
        out = out.replace(trimmed, "<redacted>");
        if let Some((_, after_scheme)) = trimmed.split_once("://") {
            let authority_end = after_scheme
                .find(['/', '?', '#'])
                .unwrap_or(after_scheme.len());
            let authority = &after_scheme[..authority_end];
            if let Some((userinfo, _)) = authority.rsplit_once('@')
                && !userinfo.is_empty()
            {
                out = out.replace(userinfo, "<redacted>");
            }
        }
    }
    out
}

/// A probe that did not connect.
fn failed(cfg: &ResolvedConfig, target: String, elapsed_ms: u128, error: String) -> ProbeResult {
    ProbeResult {
        ok: false,
        driver: cfg.display_name.to_owned(),
        target,
        version: None,
        elapsed_ms,
        error: Some(error),
    }
}

/// Where a DSN points, as [`describe_target`] formats it, or a placeholder
/// when the DSN does not parse.
pub fn safe_target(driver: SqlDriver, dsn: &str) -> String {
    match parse_dsn(driver, dsn) {
        Ok(parts) => describe_target(&parts),
        Err(_) => UNPARSEABLE.to_owned(),
    }
}

/// A minimal read-only config for probing a DSN that has no `.mcp.json`
/// behind it. Uses a short timeout so a wrong host fails promptly.
pub fn probe_config(info: DriverInfo) -> ResolvedConfig {
    ResolvedConfig {
        name: "default".to_owned(),
        label: String::new(),
        driver: info.display_name.to_owned(),
        host: String::new(),
        port: 0,
        user: String::new(),
        password: String::new(),
        password_cmd: String::new(),
        database: String::new(),
        oracle_sid: String::new(),
        dsn: String::new(),
        dsn_cmd: String::new(),
        allow_unfiltered_writes: false,
        max_rows: 500,
        max_rows_affected: None,
        compact: false,
        max_cell_bytes: 8192,
        max_result_bytes: 262_144,
        sql_driver: info.sql_driver,
        display_name: info.display_name,
        perms: parse_perms("read").expect("\"read\" is a valid permission list"),
        timeout: Duration::from_secs(15),
        secret_timeout: Duration::from_secs(15),
    }
}

/// Prints how a probe went: success and the server version on stdout, or the
/// failure on stderr with its reason on stdout.
pub fn report_probe(c: &mut Console, r: &ProbeResult) {
    if r.ok {
        c.success(&format!(
            "Connected to {} {} in {}ms",
            r.driver, r.target, r.elapsed_ms
        ));
        if let Some(version) = non_empty(&r.version) {
            c.dim(version);
        }
        return;
    }
    c.error(&format!(
        "Could not connect to {} {} ({}ms)",
        r.driver, r.target, r.elapsed_ms
    ));
    if let Some(error) = non_empty(&r.error) {
        c.dim(error);
    }
}

fn non_empty(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// Runs a connection test: [`LiveProber`], or a stand-in under test.
pub trait Prober {
    fn probe(&self, cfg: &ResolvedConfig, dsn: &str) -> ProbeResult;
}

/// Probes for real, on a runtime of its own.
pub struct LiveProber;

impl Prober for LiveProber {
    fn probe(&self, cfg: &ResolvedConfig, dsn: &str) -> ProbeResult {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                let result = runtime.block_on(probe_connection(cfg, dsn));
                // An Oracle socket operation may outlive its async caller.
                runtime.shutdown_background();
                result
            }
            Err(err) => failed(
                cfg,
                safe_target(cfg.sql_driver, dsn),
                0,
                sanitize_dsn_from_error(&err.to_string(), dsn),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::logger::SharedBuf;
    use crate::cli::style::Style;
    use crate::drivers::resolve_driver;
    use crate::permissions::Op;

    fn info(driver: &str) -> DriverInfo {
        resolve_driver(driver).expect("a known driver")
    }

    #[test]
    fn safe_target_describes_where_a_dsn_points() {
        assert_eq!(
            safe_target(SqlDriver::Pgx, "postgres://u:secret@127.0.0.1:1/d"),
            "127.0.0.1:1/d"
        );
        assert_eq!(
            safe_target(SqlDriver::Oracle, "oracle://u:secret@h:1521/?SID=XE"),
            "h:1521/SID=XE"
        );
        assert_eq!(
            safe_target(
                SqlDriver::SqlServer,
                "sqlserver://sa:secret@sql.corp?database=sales&instance=SQLEXPRESS"
            ),
            r"sql.corp\SQLEXPRESS/sales"
        );
        assert_eq!(safe_target(SqlDriver::Pgx, "postgres://h"), "h");
    }

    #[test]
    fn safe_target_uses_placeholder_for_unparseable_dsn() {
        for dsn in ["not a url", "", "postgres://u:p@[::1/d"] {
            assert_eq!(
                safe_target(SqlDriver::Pgx, dsn),
                "(unparseable connection string)",
                "{dsn:?}"
            );
        }
    }

    #[test]
    fn sanitize_dsn_from_error_redacts_full_dsn_and_userinfo() {
        let dsn = "postgres://alice:s3cr3t@db.internal:5432/app";
        let leaked = format!("failed connecting to {dsn}");
        let cleaned = sanitize_dsn_from_error(&leaked, dsn);
        assert!(!cleaned.contains("s3cr3t"), "{cleaned}");
        assert!(cleaned.contains("<redacted>"), "{cleaned}");

        let partial = "invalid credentials alice:s3cr3t on db.internal";
        let cleaned = sanitize_dsn_from_error(partial, dsn);
        assert!(!cleaned.contains("s3cr3t"), "{cleaned}");
    }

    #[test]
    fn probe_config_uses_v2_defaults_with_short_timeout() {
        let cfg = probe_config(info("sqlserver"));
        assert_eq!(cfg.name, "default");
        assert_eq!(cfg.label, "");
        assert_eq!(cfg.driver, "sqlserver");
        assert_eq!(cfg.sql_driver, SqlDriver::SqlServer);
        assert_eq!(cfg.display_name, "sqlserver");
        assert_eq!(cfg.port, 0);
        assert!(!cfg.allow_unfiltered_writes);
        assert_eq!(cfg.max_rows, 500);
        assert_eq!(cfg.max_rows_affected, None);
        assert!(!cfg.compact);
        assert_eq!(cfg.max_cell_bytes, 8192);
        assert_eq!(cfg.max_result_bytes, 262_144);
        assert_eq!(cfg.perms.iter().copied().collect::<Vec<_>>(), [Op::Read]);
        assert_eq!(cfg.timeout, Duration::from_secs(15));
        assert_eq!(cfg.secret_timeout, Duration::from_secs(15));
    }

    fn result(ok: bool, version: Option<&str>, error: Option<&str>) -> ProbeResult {
        ProbeResult {
            ok,
            driver: "postgres".to_owned(),
            target: "h:5432/d".to_owned(),
            version: version.map(str::to_owned),
            elapsed_ms: 42,
            error: error.map(str::to_owned),
        }
    }

    fn reported(style: Style, r: &ProbeResult) -> (String, String) {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut console = Console::new(Box::new(out.clone()), Box::new(err.clone()), style);
        report_probe(&mut console, r);
        (out.contents(), err.contents())
    }

    fn streams(stdout: &str, stderr: &str) -> (String, String) {
        (stdout.to_owned(), stderr.to_owned())
    }

    #[test]
    fn report_probe_formats_success_and_failure() {
        let p = Style::PLAIN;
        assert_eq!(
            reported(p, &result(true, Some("PostgreSQL 16.4"), None)),
            streams(
                "  ✔ Connected to postgres h:5432/d in 42ms\n  PostgreSQL 16.4\n",
                ""
            )
        );
        assert_eq!(
            reported(p, &result(false, None, Some("connection refused"))),
            streams(
                "  connection refused\n",
                "  ✘ Could not connect to postgres h:5432/d (42ms)\n"
            )
        );
    }

    #[tokio::test]
    async fn a_refused_connection_fails_without_leaking_credentials() {
        let dsn = "postgres://u:secret@127.0.0.1:1/d";
        let r = probe_connection(&probe_config(info("postgres")), dsn).await;
        assert!(!r.ok);
        assert_eq!(r.driver, "postgres");
        assert_eq!(r.target, "127.0.0.1:1/d");
        assert_eq!(r.version, None);
        let error = r.error.expect("a failure has a reason");
        assert!(!error.is_empty());
        assert!(!error.contains("secret"), "{error}");
    }

    #[tokio::test]
    async fn a_dsn_option_the_driver_rejects_reports_its_reason() {
        let dsn = "postgres://h/db?sslkey=/client.key";
        let r = probe_connection(&probe_config(info("postgres")), dsn).await;
        assert!(!r.ok);
        assert_eq!(r.target, "h/db");
        assert_eq!(
            r.error.as_deref(),
            Some("postgres DSN option \"sslkey\" is not supported")
        );
    }

    #[test]
    fn live_prober_runs_on_its_own_runtime() {
        let dsn = "postgres://u@127.0.0.1:1/d";
        let r = LiveProber.probe(&probe_config(info("postgres")), dsn);
        assert!(!r.ok);
        assert_eq!(r.target, "127.0.0.1:1/d");
        assert!(r.error.is_some_and(|e| !e.is_empty()));
    }
}
