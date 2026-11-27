//! Connection tests, the port of cli/probe.ts: open a connection, run the
//! adapter's probe and report what happened. The DSN is never echoed, only
//! the host and database it points at, so the output is safe to paste into a
//! bug report.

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
    /// host:port/database; never contains the password.
    pub target: String,
    /// The server's version banner, when the connection succeeded.
    pub version: Option<String>,
    pub elapsed_ms: u128,
    pub error: Option<String>,
}

/// The target shown for a DSN that does not parse.
const UNPARSEABLE: &str = "(unparseable connection string)";

/// Opens the connection, runs the adapter's probe, always closes it. Never
/// echoes the DSN.
pub async fn probe_connection(cfg: &ResolvedConfig, dsn: &str) -> ProbeResult {
    let target = safe_target(cfg.sql_driver, dsn);
    let started = Instant::now();
    let (outcome, elapsed_ms) = match open_adapter(cfg, dsn).await {
        Ok(adapter) => {
            let version = adapter.probe().await;
            // Timed before closing, as the TypeScript build's `finally` ran
            // after the result was built.
            let elapsed_ms = started.elapsed().as_millis();
            adapter.close().await;
            (version, elapsed_ms)
        }
        Err(err) => (Err(err), started.elapsed().as_millis()),
    };
    match outcome {
        Ok(version) => ProbeResult {
            ok: true,
            driver: cfg.display_name.to_owned(),
            target,
            version: Some(version),
            elapsed_ms,
            error: None,
        },
        Err(err) => failed(cfg, target, elapsed_ms, error_message(&err)),
    }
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

/// Where a DSN points, as describe_target words it, or a placeholder when
/// the DSN does not parse.
pub fn safe_target(driver: SqlDriver, dsn: &str) -> String {
    match parse_dsn(driver, dsn) {
        Ok(parts) => describe_target(&parts),
        Err(_) => UNPARSEABLE.to_owned(),
    }
}

/// A minimal config for probing a DSN that has no .mcp.json behind it. Only
/// the driver identity and the caps a probe can touch matter; the timeout is
/// shorter than the server's default so a wrong host fails while you are
/// still watching.
pub fn probe_config(info: DriverInfo) -> ResolvedConfig {
    ResolvedConfig {
        name: "default".to_owned(),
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
        max_cell_bytes: 8192,
        max_result_bytes: 0,
        sql_driver: info.sql_driver,
        display_name: info.display_name,
        perms: parse_perms("read").expect("\"read\" is a valid permission list"),
        timeout: Duration::from_secs(15),
    }
}

/// Prints how a probe went: success and the server version on stdout, or
/// the failure on stderr with its reason on stdout.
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

/// The text, unless it is missing or empty: JavaScript's truthiness.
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
            Ok(runtime) => runtime.block_on(probe_connection(cfg, dsn)),
            Err(err) => failed(cfg, safe_target(cfg.sql_driver, dsn), 0, err.to_string()),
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

    // safe_target: the targets describeTarget(parseDsn(...)) gave.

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
        assert_eq!(safe_target(SqlDriver::Pgx, "postgres://h"), "h");
    }

    #[test]
    fn safe_target_has_a_placeholder_for_a_dsn_that_does_not_parse() {
        for dsn in ["not a url", "", "postgres://u:p@[::1/d"] {
            assert_eq!(
                safe_target(SqlDriver::Pgx, dsn),
                "(unparseable connection string)",
                "{dsn:?}"
            );
        }
    }

    #[test]
    fn probe_config_is_a_minimal_read_only_config_with_a_short_timeout() {
        let cfg = probe_config(info("sqlserver"));
        assert_eq!(cfg.name, "default");
        assert_eq!(cfg.driver, "sqlserver");
        assert_eq!(cfg.sql_driver, SqlDriver::SqlServer);
        assert_eq!(cfg.display_name, "sqlserver");
        for (field, value) in [
            ("host", &cfg.host),
            ("user", &cfg.user),
            ("password", &cfg.password),
            ("password_cmd", &cfg.password_cmd),
            ("database", &cfg.database),
            ("oracle_sid", &cfg.oracle_sid),
            ("dsn", &cfg.dsn),
            ("dsn_cmd", &cfg.dsn_cmd),
        ] {
            assert_eq!(value, "", "{field}");
        }
        assert_eq!(cfg.port, 0);
        assert!(!cfg.allow_unfiltered_writes);
        assert_eq!(cfg.max_rows, 500);
        assert_eq!(cfg.max_cell_bytes, 8192);
        assert_eq!(cfg.max_result_bytes, 0);
        assert_eq!(cfg.perms.iter().copied().collect::<Vec<_>>(), [Op::Read]);
        assert_eq!(cfg.timeout, Duration::from_secs(15));

        let cfg = probe_config(info("postgresql"));
        assert_eq!(cfg.driver, "postgres");
        assert_eq!(cfg.sql_driver, SqlDriver::Pgx);
    }

    // report_probe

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

    /// What report_probe printed: (stdout, stderr).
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
    fn a_connection_that_worked_is_reported_on_stdout_with_its_version() {
        let p = Style::PLAIN;
        assert_eq!(
            reported(p, &result(true, Some("PostgreSQL 16.4 on aarch64"), None)),
            streams(
                "  ✔ Connected to postgres h:5432/d in 42ms\n  PostgreSQL 16.4 on aarch64\n",
                ""
            )
        );
        for version in [None, Some("")] {
            assert_eq!(
                reported(p, &result(true, version, None)),
                streams("  ✔ Connected to postgres h:5432/d in 42ms\n", ""),
                "{version:?}"
            );
        }
    }

    #[test]
    fn a_connection_that_failed_is_reported_on_stderr_with_the_reason_on_stdout() {
        let p = Style::PLAIN;
        assert_eq!(
            reported(
                p,
                &result(false, None, Some("connect ECONNREFUSED 127.0.0.1:1"))
            ),
            streams(
                "  connect ECONNREFUSED 127.0.0.1:1\n",
                "  ✘ Could not connect to postgres h:5432/d (42ms)\n"
            )
        );
        for error in [None, Some("")] {
            assert_eq!(
                reported(p, &result(false, None, error)),
                streams("", "  ✘ Could not connect to postgres h:5432/d (42ms)\n"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_report_is_coloured_as_the_logger_colours() {
        let colour = Style { enabled: true };
        assert_eq!(
            reported(colour, &result(true, Some("v1"), None)),
            streams(
                "  \x1b[32m✔\x1b[39m Connected to postgres h:5432/d in 42ms\n  \x1b[2mv1\x1b[22m\n",
                ""
            )
        );
        assert_eq!(
            reported(colour, &result(false, None, Some("boom"))),
            streams(
                "  \x1b[2mboom\x1b[22m\n",
                "  \x1b[31m✘\x1b[39m Could not connect to postgres h:5432/d (42ms)\n"
            )
        );
    }

    // probe_connection

    #[tokio::test]
    async fn a_connection_that_is_refused_fails_with_its_reason() {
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
    async fn a_dsn_the_driver_refuses_fails_with_the_driver_s_reason() {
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
    fn the_live_prober_runs_the_probe_on_its_own_runtime() {
        let dsn = "postgres://u@127.0.0.1:1/d";
        let r = LiveProber.probe(&probe_config(info("postgres")), dsn);
        assert!(!r.ok);
        assert_eq!(r.target, "127.0.0.1:1/d");
        assert!(r.error.is_some_and(|e| !e.is_empty()));
    }
}
