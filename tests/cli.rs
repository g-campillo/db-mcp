//! End-to-end tests of the `db-mcp` binary: exit codes, stdout/stderr routing,
//! clap help/version, `doctor`, `test`, `serve`, bare-launch server mode, and
//! pre-Keychain validation. Hermetic: no live database or real macOS Keychain
//! access.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use db_mcp::cli;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn banner() -> String {
    format!("\n  db-mcp v{VERSION}\n\n")
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `db-mcp` with `args` and a clean environment holding only `HOME` (pointed
/// at `home`) and `PATH`, so ambient `DB_*`, colour settings, or stale user
/// files never leak into tests.
fn db_mcp_in(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_db-mcp"));
    command.args(args).env_clear();
    command.env("HOME", home);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

fn outcome(output: std::process::Output) -> Outcome {
    Outcome {
        code: output.status.code().expect("db-mcp exits normally"),
        stdout: String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    }
}

fn run_with(args: &[&str], stdin: Stdio) -> Outcome {
    let home = tempfile::tempdir().unwrap();
    let output = db_mcp_in(home.path(), args)
        .stdin(stdin)
        .output()
        .expect("db-mcp runs");
    outcome(output)
}

fn run(args: &[&str]) -> Outcome {
    run_with(args, Stdio::null())
}

#[test]
fn probes_bound_the_login_handshake_even_when_tcp_connects() {
    // Keep the socket listening, but never answer the driver's startup packet.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dsn = format!(
        "postgres://user:private@{}/db",
        listener.local_addr().unwrap()
    );
    for cmd in ["test", "doctor"] {
        let out = run_env(
            &[cmd],
            &[
                ("DB_DRIVER", "postgres"),
                ("DB_DSN", &dsn),
                ("DB_QUERY_TIMEOUT", "100ms"),
            ],
        );
        assert_eq!(out.code, 1);
        let combined = format!("{}{}", out.stdout, out.stderr);
        assert!(combined.contains("probe timed out"), "{combined}");
        assert!(!combined.contains("private"));
    }
}

fn run_piped(args: &[&str], input: &str) -> Outcome {
    let home = tempfile::tempdir().unwrap();
    let mut child = db_mcp_in(home.path(), args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("db-mcp runs");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(input.as_bytes()).expect("input is written");
    drop(stdin);
    outcome(child.wait_with_output().expect("db-mcp exits"))
}

fn run_env(args: &[&str], env: &[(&str, &str)]) -> Outcome {
    let home = tempfile::tempdir().unwrap();
    let output = db_mcp_in(home.path(), args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("db-mcp runs");
    outcome(output)
}

fn help_for(path: &[&str]) -> String {
    let mut tree = cli::command();
    tree.build();
    let mut cmd = &mut tree;
    for name in path {
        cmd = cmd.find_subcommand_mut(name).expect("a registered command");
    }
    cmd.render_help().to_string()
}

#[test]
fn help_prints_overview_to_stdout() {
    let expected = help_for(&[]);
    for args in [&["--help"][..], &["-h"], &["help"]] {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, expected, "{args:?}");
        assert_eq!(out.stderr, "", "{args:?}");
        assert!(out.stdout.contains("doctor"), "{args:?}");
        assert!(out.stdout.contains("DB_LABEL"), "{args:?}");
        assert!(out.stdout.contains("find_relationships"), "{args:?}");
    }
}

#[test]
fn version_prints_crate_version_to_stdout() {
    let want = format!("db-mcp {VERSION}\n");
    for args in [&["-V"][..], &["--version"]] {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, want, "{args:?}");
        assert_eq!(out.stderr, "", "{args:?}");
    }
    for args in [&["keychain", "-V"][..], &["keychain", "add", "--version"]] {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert!(out.stdout.contains(VERSION), "{args:?}: {}", out.stdout);
        assert_eq!(out.stderr, "", "{args:?}");
    }
}

#[test]
fn subcommand_help_goes_to_stdout() {
    let cases: [(&[&str], &[&str]); 9] = [
        (&["doctor", "--help"], &["doctor"]),
        (&["test", "--help"], &["test"]),
        (&["serve", "--help"], &["serve"]),
        (&["keychain", "--help"], &["keychain"]),
        (&["keychain", "-h"], &["keychain"]),
        (&["help", "keychain"], &["keychain"]),
        (&["keychain", "help"], &["keychain"]),
        (&["keychain", "help", "add"], &["keychain", "add"]),
        (&["keychain", "add", "--help"], &["keychain", "add"]),
    ];
    for (args, path) in cases {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, help_for(path), "{args:?}");
        assert_eq!(out.stderr, "", "{args:?}");
    }
}

#[test]
fn argument_errors_go_to_stderr_and_exit_nonzero() {
    let cases: [&[&str]; 9] = [
        &["foo"],
        &["keychain", "foo"],
        &["test", "extra"],
        &["doctor", "extra"],
        &["keychain", "add", "a", "b"],
        &["--bogus"],
        &["-x"],
        &["help", "foo"],
        &["--"],
    ];
    for args in cases {
        let out = run(args);
        assert_ne!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn keychain_alone_prints_its_help_to_stderr_and_exits_nonzero() {
    let out = run(&["keychain"]);
    assert_ne!(out.code, 0);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, help_for(&["keychain"]));
}

#[test]
fn test_reports_a_refused_connection_without_leaking_password() {
    let env = [
        ("DB_DRIVER", "postgres"),
        ("DB_HOST", "127.0.0.1"),
        ("DB_PORT", "1"),
        ("DB_USER", "u"),
        ("DB_PASSWORD", "hunter2secret"),
        ("DB_NAME", "d"),
        ("DB_AUDIT_DISABLED", "true"),
    ];
    let out = run_env(&["test"], &env);
    assert_eq!(out.code, 1);
    let failure = format!(
        "{}  ✘ Could not connect to postgres 127.0.0.1:1/d (",
        banner()
    );
    assert!(out.stderr.starts_with(&failure), "{}", out.stderr);
    assert!(out.stderr.ends_with("ms)\n"), "{}", out.stderr);
    assert!(!out.stderr.contains("hunter2secret"));
    assert!(!out.stdout.contains("hunter2secret"));
    let reason = out
        .stdout
        .strip_prefix("  ")
        .and_then(|s| s.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("{:?}", out.stdout));
    assert!(!reason.is_empty() && !reason.contains('\n'), "{reason:?}");
}

#[test]
fn test_reports_configuration_and_sanitized_secret_command_errors() {
    let cases: [(&[(&str, &str)], &str); 3] = [
        (&[], NO_DATABASE),
        (
            &[("DB_DRIVER", "postgres")],
            "host is required (set DB_HOST, or use DB_DSN_CMD)",
        ),
        (
            &[
                ("DB_DRIVER", "postgres"),
                ("DB_DSN_CMD", "echo hunter2; echo oops >&2; exit 3"),
            ],
            "dsn_cmd for default: the command failed (exit status: 3); run it in a terminal to see why",
        ),
    ];
    for (env, message) in cases {
        let mut env = env.to_vec();
        env.push(("DB_AUDIT_DISABLED", "true"));
        let out = run_env(&["test"], &env);
        assert_eq!(out.code, 1, "{env:?}");
        assert_eq!(out.stdout, "", "{env:?}");
        assert_eq!(
            out.stderr,
            format!("{}  ✘ {message}\n", banner()),
            "{env:?}"
        );
        assert!(!out.stderr.contains("hunter2"), "{env:?}");
        assert!(!out.stderr.contains("oops"), "{env:?}");
    }
}

#[test]
fn doctor_reports_effective_settings_audit_credentials_and_sanitized_probe_failure() {
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("audit.jsonl");
    let audit_str = audit_path.to_str().unwrap();

    let env = [
        ("DB_DRIVER", "postgres"),
        ("DB_LABEL", "billing-dev"),
        ("DB_HOST", "127.0.0.1"),
        ("DB_PORT", "1"),
        ("DB_USER", "app"),
        ("DB_PASSWORD", "hunter2secret"),
        ("DB_NAME", "billing"),
        ("DB_PERMISSIONS", "read,create"),
        ("DB_MAX_ROWS", "250"),
        ("DB_MAX_ROWS_AFFECTED", "10"),
        ("DB_RESULT_FORMAT", "compact"),
        ("DB_SECRET_TIMEOUT", "12s"),
        ("DB_AUDIT_PATH", audit_str),
        ("DB_AUDIT_SQL", "full"),
        ("DB_AUDIT_DENIED", "false"),
    ];
    let out = run_env(&["doctor"], &env);
    assert_eq!(out.code, 1, "refused DB probe must exit 1");
    assert!(
        out.stdout.contains("Config: postgres (label: billing-dev)"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("permissions: read, create (unfiltered writes: denied)"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("max_rows=250, max_rows_affected=10, max_cell_bytes=8192, max_result_bytes=262144, format=compact"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("timeouts: query=30s, secret=12s"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains(&format!("Audit: writable ({audit_str})")),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("sql=full, denied=false"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("Credentials: resolved (postgres 127.0.0.1:1/billing)"),
        "{}",
        out.stdout
    );
    assert!(
        out.stderr
            .contains("Could not connect to postgres 127.0.0.1:1/billing"),
        "{}",
        out.stderr
    );
    assert!(!out.stdout.contains("hunter2secret"));
    assert!(!out.stderr.contains("hunter2secret"));
    assert!(audit_path.exists());
}

#[test]
fn doctor_sanitizes_failing_dsn_cmd_and_reports_unwritable_audit() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let bad_audit = blocker.join("audit.jsonl");

    let env = [
        ("DB_DRIVER", "postgres"),
        ("DB_DSN_CMD", "echo hunter2; echo secret_stderr >&2; exit 7"),
        ("DB_AUDIT_PATH", bad_audit.to_str().unwrap()),
    ];
    let out = run_env(&["doctor"], &env);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("✘ Audit:"), "{}", out.stderr);
    assert!(
        out.stderr.contains(
            "✘ Credentials: dsn_cmd for default: the command failed (exit status: 7); run it in a terminal to see why"
        ),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("hunter2"), "{}", out.stderr);
    assert!(!out.stderr.contains("secret_stderr"), "{}", out.stderr);
    assert!(!out.stdout.contains("hunter2"), "{}", out.stdout);
}

#[test]
fn doctor_fails_cleanly_on_missing_config() {
    let out = run_env(&["doctor"], &[("DB_AUDIT_DISABLED", "true")]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("✘ Config:"), "{}", out.stderr);
    assert!(out.stdout.contains("Audit: disabled"), "{}", out.stdout);
}

// Each keychain binary test below validates arguments or reads EOF BEFORE
// touching the macOS Keychain, so ordinary tests never access the Keychain.

const INVALID_NAME: &str = "invalid name: use letters, digits, dot, dash or underscore only";
const NAME_LABEL: &str = "  ? Connection name (stored as db-mcp/<name>) ";

#[test]
fn keychain_add_and_update_refuse_invalid_names_without_touching_keychain() {
    let out = run_piped(&["keychain", "add"], "bad name!\n");
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, NAME_LABEL);
    assert_eq!(out.stderr, format!("{}  ✘ {INVALID_NAME}\n", banner()));

    for args in [
        &["keychain", "add", "bad name!"],
        &["keychain", "update", "bad name!"],
    ] {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(
            out.stderr,
            format!("{}  ✘ {INVALID_NAME}\n", banner()),
            "{args:?}"
        );
    }
}

#[test]
fn keychain_add_fails_when_input_ends_before_every_answer() {
    let out = run(&["keychain", "add"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, NAME_LABEL);
    assert_eq!(
        out.stderr,
        format!(
            "{}  ✘ input ended before every question was answered\n",
            banner()
        )
    );
}

#[test]
fn keychain_rename_delete_and_test_reject_invalid_names_without_touching_keychain() {
    let cases: [(&[&str], &str); 4] = [
        (
            &["keychain", "rename", "zzz-a", "bad/name"],
            "invalid name \"bad/name\": use letters, digits, dot, dash or underscore only",
        ),
        (
            &["keychain", "rename", "zzz-a", "zzz-a"],
            "the new name is the same as the old one",
        ),
        (
            &["keychain", "delete", "has space"],
            "invalid name \"has space\": use letters, digits, dot, dash or underscore only",
        ),
        (
            &["keychain", "test", "has space"],
            "invalid name \"has space\": use letters, digits, dot, dash or underscore only",
        ),
    ];
    for (args, message) in cases {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(
            out.stderr,
            format!("{}  ✘ {message}\n", banner()),
            "{args:?}"
        );
    }
}

const NO_DATABASE: &str = "no database configured: set DB_DRIVER plus either DB_DSN_CMD (a command yielding the full connection string) or DB_HOST/DB_USER/DB_NAME in this project's .mcp.json env";

/// Valid `DB_*` config whose database is never reached on immediate EOF.
const SERVER_ENV: [(&str, &str); 5] = [
    ("DB_DRIVER", "postgres"),
    ("DB_HOST", "h"),
    ("DB_USER", "u"),
    ("DB_NAME", "d"),
    ("DB_AUDIT_DISABLED", "true"),
];

#[test]
fn a_bare_launch_on_a_pipe_is_server_mode() {
    let out = run_with(&[], Stdio::piped());
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, format!("db-mcp: {NO_DATABASE}\n"));

    // Input that ends at once is a client that went away cleanly.
    let home = tempfile::tempdir().unwrap();
    let output = db_mcp_in(home.path(), &[])
        .envs(SERVER_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("db-mcp runs");
    let out = outcome(output);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, "");
}

#[test]
fn serve_forces_server_mode_after_the_banner() {
    let out = run(&["serve"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, format!("{}  ✘ {NO_DATABASE}\n", banner()));

    let home = tempfile::tempdir().unwrap();
    let output = db_mcp_in(home.path(), &["serve"])
        .envs(SERVER_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("db-mcp runs");
    let out = outcome(output);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, banner());
}
