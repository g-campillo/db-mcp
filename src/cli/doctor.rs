//! `db-mcp doctor`: validates configuration, reports effective permissions and
//! limits, checks audit log writability, resolves credentials, and probes the
//! database — without ever printing secrets.

use anyhow::Result;

use super::logger::Console;
use super::probe::{LiveProber, Prober, report_probe, sanitize_dsn_from_error};
use crate::audit::Auditor;
use crate::config::{ResolvedConfig, load_config_from_env};
use crate::connection::Connection;
use crate::dsn::{describe_target, driver_from_dsn, parse_dsn};
use crate::errors::error_message;
use crate::paths::app_config_dir;
use crate::permissions::perms_to_string;

/// Runs `db-mcp doctor` against the process environment. Returns `true` when
/// every check passed, `false` when any check failed.
pub fn run_doctor_from_env(console: &mut Console) -> bool {
    if let Ok(dir) = app_config_dir() {
        let stale = dir.join("config.json");
        if stale.exists() {
            console.warn(&format!(
                "Stale global config {} is ignored; move settings into .mcp.json and remove it",
                stale.display()
            ));
        }
    }

    let cfg_result = load_config_from_env();
    let audit_result = Auditor::open_from_env();
    let prober = LiveProber;
    run_doctor(
        cfg_result,
        audit_result,
        |cfg| {
            let conn = Connection::new(cfg.clone());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(super::interruptible(conn.resolve_dsn()))
        },
        &prober,
        console,
    )
}

/// Core doctor runner with injectable inputs so every failure mode can be
/// tested without a live database or ambient environment.
pub fn run_doctor(
    cfg_result: Result<ResolvedConfig>,
    audit_result: Result<Option<Auditor>>,
    resolve: impl FnOnce(&ResolvedConfig) -> Result<String>,
    prober: &dyn Prober,
    c: &mut Console,
) -> bool {
    let mut all_ok = true;

    // 1. Config & effective permissions/settings
    let cfg = match cfg_result {
        Ok(cfg) => {
            report_config(c, &cfg);
            Some(cfg)
        }
        Err(err) => {
            c.error(&format!("Config: {}", error_message(&err)));
            all_ok = false;
            None
        }
    };

    // 2. Audit log writability & settings
    match audit_result {
        Ok(None) => {
            c.warn("Audit: disabled (DB_AUDIT_DISABLED=true)");
        }
        Ok(Some(auditor)) => {
            let sql_mode = if auditor.include_sql() {
                "full"
            } else {
                "metadata"
            };
            let denied = if auditor.include_denials() {
                "true"
            } else {
                "false"
            };
            c.success(&format!("Audit: writable ({})", auditor.path().display()));
            c.dim(&format!("  sql={sql_mode}, denied={denied}"));
        }
        Err(err) => {
            c.error(&format!("Audit: {}", error_message(&err)));
            all_ok = false;
        }
    }

    // 3. Credential resolution & 4. Database probe
    let Some(cfg) = cfg else {
        return false;
    };

    match resolve(&cfg) {
        Ok(dsn) => match parse_dsn(cfg.sql_driver, &dsn) {
            Ok(parts) => {
                let target = describe_target(&parts);
                c.success(&format!(
                    "Credentials: resolved ({} {target})",
                    cfg.display_name
                ));
                if let Some(inferred) = driver_from_dsn(&dsn)
                    && inferred.sql_driver != cfg.sql_driver
                {
                    c.warn(&format!(
                        "DSN scheme looks like {}, but DB_DRIVER is {}",
                        inferred.display_name, cfg.display_name
                    ));
                }
                let result = prober.probe(&cfg, &dsn);
                report_probe(c, &result);
                if !result.ok {
                    all_ok = false;
                }
            }
            Err(err) => {
                let msg = sanitize_dsn_from_error(&error_message(&err), &dsn);
                c.error(&format!("Credentials: {msg}"));
                all_ok = false;
            }
        },
        Err(err) => {
            let msg = sanitize_config_error(&error_message(&err), &cfg);
            c.error(&format!("Credentials: {msg}"));
            all_ok = false;
        }
    }

    all_ok
}

fn report_config(c: &mut Console, cfg: &ResolvedConfig) {
    let label_note = if cfg.label.is_empty() {
        "default (DB_LABEL unset)".to_owned()
    } else {
        cfg.label.clone()
    };
    c.success(&format!(
        "Config: {} (label: {label_note})",
        cfg.display_name
    ));
    c.dim(&format!(
        "  permissions: {} (unfiltered writes: {})",
        perms_to_string(&cfg.perms),
        if cfg.allow_unfiltered_writes {
            "allowed"
        } else {
            "denied"
        }
    ));
    c.dim(&format!("  credentials: {}", credential_source(cfg)));

    let max_affected = cfg
        .max_rows_affected
        .map_or_else(|| "unlimited".to_owned(), |n| n.to_string());
    let cell_cap = format_byte_cap(cfg.max_cell_bytes);
    let result_cap = format_byte_cap(cfg.max_result_bytes);
    let format = if cfg.compact { "compact" } else { "objects" };
    c.dim(&format!(
        "  limits: max_rows={}, max_rows_affected={max_affected}, max_cell_bytes={cell_cap}, max_result_bytes={result_cap}, format={format}",
        cfg.max_rows
    ));
    c.dim(&format!(
        "  timeouts: query={}, secret={}",
        humantime::format_duration(cfg.timeout),
        humantime::format_duration(cfg.secret_timeout),
    ));
}

fn credential_source(cfg: &ResolvedConfig) -> &'static str {
    if !cfg.dsn_cmd.is_empty() {
        "DB_DSN_CMD"
    } else if !cfg.dsn.is_empty() {
        "DB_DSN (inline — prefer DB_DSN_CMD)"
    } else if !cfg.password_cmd.is_empty() {
        "discrete fields (DB_PASSWORD_CMD)"
    } else if !cfg.password.is_empty() {
        "discrete fields (DB_PASSWORD inline)"
    } else {
        "discrete fields (no password)"
    }
}

fn format_byte_cap(bytes: usize) -> String {
    if bytes == 0 {
        "unlimited".to_owned()
    } else {
        bytes.to_string()
    }
}

/// Scrubs any inline DSN or command string that could accidentally appear in
/// an error message.
fn sanitize_config_error(message: &str, cfg: &ResolvedConfig) -> String {
    let mut out = sanitize_dsn_from_error(message, &cfg.dsn);
    if !cfg.dsn_cmd.is_empty() {
        out = out.replace(&cfg.dsn_cmd, "<redacted>");
    }
    if !cfg.password_cmd.is_empty() {
        out = out.replace(&cfg.password_cmd, "<redacted>");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use anyhow::anyhow;

    use super::*;
    use crate::cli::logger::SharedBuf;
    use crate::cli::probe::{ProbeResult, safe_target};
    use crate::cli::style::Style;
    use crate::config::load_config;

    struct StubProber {
        ok: bool,
        version: Option<&'static str>,
        error: Option<&'static str>,
    }

    impl Prober for StubProber {
        fn probe(&self, cfg: &ResolvedConfig, dsn: &str) -> ProbeResult {
            ProbeResult {
                ok: self.ok,
                driver: cfg.display_name.to_owned(),
                target: safe_target(cfg.sql_driver, dsn),
                version: self.version.map(str::to_owned),
                elapsed_ms: 5,
                error: self.error.map(str::to_owned),
            }
        }
    }

    fn cfg_from(vars: &[(&str, &str)]) -> Result<ResolvedConfig> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        load_config(|k| map.get(k).cloned())
    }

    fn audit_from(vars: &[(&str, &str)]) -> Result<Option<Auditor>> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Auditor::open(|k| map.get(k).cloned())
    }

    #[test]
    fn doctor_passes_when_config_audit_credentials_and_probe_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let audit_str = audit_path.to_str().unwrap();

        let cfg = cfg_from(&[
            ("DB_DRIVER", "postgres"),
            ("DB_LABEL", "billing-dev"),
            (
                "DB_DSN_CMD",
                "security find-generic-password -s db-mcp/billing-dev -w",
            ),
            ("DB_PERMISSIONS", "read,create"),
            ("DB_MAX_ROWS_AFFECTED", "50"),
            ("DB_RESULT_FORMAT", "compact"),
            ("DB_SECRET_TIMEOUT", "10s"),
        ]);
        let audit = audit_from(&[
            ("DB_AUDIT_PATH", audit_str),
            ("DB_AUDIT_SQL", "full"),
            ("DB_AUDIT_DENIED", "false"),
        ]);
        let prober = StubProber {
            ok: true,
            version: Some("PostgreSQL 16.4"),
            error: None,
        };
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);

        let ok = run_doctor(
            cfg,
            audit,
            |_| Ok("postgres://app:hunter2@db.corp:5432/billing".to_owned()),
            &prober,
            &mut c,
        );

        assert!(ok);
        assert_eq!(err.contents(), "");
        let stdout = out.contents();
        assert!(
            stdout.contains("Config: postgres (label: billing-dev)"),
            "{stdout}"
        );
        assert!(
            stdout.contains("permissions: read, create (unfiltered writes: denied)"),
            "{stdout}"
        );
        assert!(stdout.contains("credentials: DB_DSN_CMD"), "{stdout}");
        assert!(
            stdout.contains("max_rows=500, max_rows_affected=50, max_cell_bytes=8192, max_result_bytes=262144, format=compact"),
            "{stdout}"
        );
        assert!(
            stdout.contains("timeouts: query=30s, secret=10s"),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("Audit: writable ({audit_str})")),
            "{stdout}"
        );
        assert!(stdout.contains("sql=full, denied=false"), "{stdout}");
        assert!(
            stdout.contains("Credentials: resolved (postgres db.corp:5432/billing)"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Connected to postgres db.corp:5432/billing in 5ms"),
            "{stdout}"
        );
        assert!(!stdout.contains("hunter2"), "secret must never be printed");
        assert!(
            !stdout.contains("find-generic-password"),
            "DB_DSN_CMD text must not be echoed"
        );
    }

    #[test]
    fn doctor_reports_disabled_audit_as_warning_and_succeeds() {
        let cfg = cfg_from(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://u:hunter2@h:5432/d"),
        ]);
        let audit = audit_from(&[("DB_AUDIT_DISABLED", "true")]);
        let prober = StubProber {
            ok: true,
            version: Some("PostgreSQL 16"),
            error: None,
        };
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);

        assert!(run_doctor(
            cfg,
            audit,
            |cfg| Ok(cfg.dsn.clone()),
            &prober,
            &mut c
        ));
        assert_eq!(err.contents(), "");
        assert!(out.contents().contains("Audit: disabled"));
        assert!(!out.contents().contains("hunter2"));
    }

    #[test]
    fn doctor_fails_when_audit_is_unwritable_even_if_probe_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "").unwrap();
        let bad_audit = blocker.join("audit.jsonl");

        let cfg = cfg_from(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://u:p@h:5432/d"),
        ]);
        let audit = audit_from(&[("DB_AUDIT_PATH", bad_audit.to_str().unwrap())]);
        let prober = StubProber {
            ok: true,
            version: Some("PostgreSQL 16"),
            error: None,
        };
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);

        assert!(!run_doctor(
            cfg,
            audit,
            |cfg| Ok(cfg.dsn.clone()),
            &prober,
            &mut c
        ));
        assert!(err.contents().contains("✘ Audit:"), "{}", err.contents());
    }

    #[test]
    fn doctor_sanitizes_credential_and_probe_failures() {
        let cfg = cfg_from(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://u:supersecret@127.0.0.1:1/d"),
        ]);
        let audit = audit_from(&[("DB_AUDIT_DISABLED", "true")]);
        let prober = StubProber {
            ok: false,
            version: None,
            error: Some("connection refused"),
        };
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);

        assert!(!run_doctor(
            cfg,
            audit,
            |cfg| Err(anyhow!("failed with {}", cfg.dsn)),
            &prober,
            &mut c
        ));
        assert!(
            err.contents().contains("✘ Credentials:"),
            "{}",
            err.contents()
        );
        assert!(
            !err.contents().contains("supersecret"),
            "{}",
            err.contents()
        );
        assert!(
            !out.contents().contains("supersecret"),
            "{}",
            out.contents()
        );
    }

    #[test]
    fn doctor_reports_config_and_audit_errors_together() {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut c = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);
        let prober = StubProber {
            ok: true,
            version: None,
            error: None,
        };

        assert!(!run_doctor(
            cfg_from(&[]),
            audit_from(&[("DB_AUDIT_SQL", "bogus")]),
            |_| unreachable!("resolve must not run on bad config"),
            &prober,
            &mut c
        ));
        assert!(err.contents().contains("✘ Config:"), "{}", err.contents());
        assert!(err.contents().contains("✘ Audit:"), "{}", err.contents());
    }
}
