//! The `db-mcp` binary end to end: for each invocation, the exit code and
//! what reached stdout and stderr. Every case was first run against the
//! TypeScript build.

use std::io::Write as _;
use std::process::{Command, Stdio};

use db_mcp::cli::{self, help, style::Style};

const BANNER: &str = "\n  db-mcp v1.0.0\n\n";
const HINT: &str = "(run 'db-mcp' with no arguments for the full command list)\n";

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// db-mcp with `args` and an environment holding only HOME and PATH, so no
/// colour or terminal setting leaks in.
fn db_mcp(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_db-mcp"));
    command.args(args).env_clear();
    for key in ["HOME", "PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

/// Runs db-mcp with `args` and stdin from `stdin`.
fn run_with(args: &[&str], stdin: Stdio) -> Outcome {
    let output = db_mcp(args).stdin(stdin).output().expect("db-mcp runs");
    outcome(output)
}

/// Runs db-mcp with `args` and `input` piped to its stdin.
fn run_piped(args: &[&str], input: &str) -> Outcome {
    let mut child = db_mcp(args)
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

fn outcome(output: std::process::Output) -> Outcome {
    Outcome {
        code: output.status.code().expect("db-mcp exits normally"),
        stdout: String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    }
}

fn run(args: &[&str]) -> Outcome {
    run_with(args, Stdio::null())
}

/// The overview as printed to a pipe: no colour, 80 columns.
fn overview() -> String {
    help::overview(&cli::command(), Style::PLAIN, 80)
}

/// clap's help for the command at `path`.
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
fn help_prints_the_overview_to_stdout() {
    for args in [&["--help"][..], &["-h"], &["help"]] {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, overview(), "{args:?}");
        assert_eq!(out.stderr, BANNER, "{args:?}");
    }
}

#[test]
fn version_prints_the_version_to_stdout() {
    for args in [
        &["-V"][..],
        &["--version"],
        &["keychain", "-V"],
        &["keychain", "add", "--version"],
    ] {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, "1.0.0\n", "{args:?}");
        assert_eq!(out.stderr, BANNER, "{args:?}");
    }
}

#[test]
fn argument_errors_go_to_stderr_with_the_hint_and_exit_1() {
    let cases: [&[&str]; 6] = [
        &["foo"],
        &["keychain", "foo"],
        &["test", "extra"],
        &["keychain", "add", "a", "b"],
        &["--bogus"],
        &["-x"],
    ];
    for args in cases {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert!(out.stderr.starts_with(BANNER), "{args:?}: {}", out.stderr);
        assert!(out.stderr.contains("error:"), "{args:?}: {}", out.stderr);
        assert!(out.stderr.ends_with(HINT), "{args:?}: {}", out.stderr);
    }
}

#[test]
fn keychain_alone_prints_its_help_to_stderr_and_exits_1() {
    let out = run(&["keychain"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, format!("{BANNER}{}", help_for(&["keychain"])));
}

#[test]
fn help_for_a_command_goes_to_stdout() {
    let cases: [(&[&str], &[&str]); 7] = [
        (&["keychain", "--help"], &["keychain"]),
        (&["keychain", "-h"], &["keychain"]),
        (&["help", "keychain"], &["keychain"]),
        (&["keychain", "help"], &["keychain"]),
        (&["keychain", "help", "add"], &["keychain", "add"]),
        (&["keychain", "add", "--help"], &["keychain", "add"]),
        (&["test", "--help"], &["test"]),
    ];
    for (args, path) in cases {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, help_for(path), "{args:?}");
        assert_eq!(out.stderr, BANNER, "{args:?}");
    }
}

#[test]
fn help_follows_the_path_as_far_as_it_names_commands() {
    let cases: [(&[&str], &[&str]); 3] = [
        (&["help", "keychain", "add"], &["keychain", "add"]),
        (&["help", "keychain", "foo"], &["keychain"]),
        (&["help", "test", "x"], &["test"]),
    ];
    for (args, path) in cases {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, help_for(path), "{args:?}");
    }
}

#[test]
fn the_help_command_ignores_the_help_flag() {
    let out = run(&["help", "--help"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, overview());
    let cases: [(&[&str], &[&str]); 3] = [
        (&["help", "keychain", "--help"], &["keychain"]),
        (&["keychain", "help", "--help"], &["keychain"]),
        (&["keychain", "help", "add", "--help"], &["keychain", "add"]),
    ];
    for (args, path) in cases {
        let out = run(args);
        assert_eq!(out.code, 0, "{args:?}");
        assert_eq!(out.stdout, help_for(path), "{args:?}");
    }
    let out = run(&["help", "foo", "--help"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stderr, format!("{BANNER}{}", overview()));
}

#[test]
fn help_for_an_unknown_command_is_a_usage_error() {
    for args in [&["help", "foo"][..], &["help", "help"], &["--"]] {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(out.stderr, format!("{BANNER}{}", overview()), "{args:?}");
    }
    for args in [
        &["keychain", "help", "foo"][..],
        &["keychain", "help", "help"],
    ] {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(
            out.stderr,
            format!("{BANNER}{}", help_for(&["keychain"])),
            "{args:?}"
        );
    }
}

/// Runs db-mcp with `args`, the variables `env` added to HOME and PATH,
/// and stdin from /dev/null.
fn run_env(args: &[&str], env: &[(&str, &str)]) -> Outcome {
    let output = db_mcp(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("db-mcp runs");
    outcome(output)
}

#[test]
fn test_reports_a_connection_that_fails_and_exits_1() {
    let env = [
        ("DB_DRIVER", "postgres"),
        ("DB_HOST", "127.0.0.1"),
        ("DB_PORT", "1"),
        ("DB_USER", "u"),
        ("DB_NAME", "d"),
        ("DB_AUDIT_DISABLED", "true"),
    ];
    let out = run_env(&["test"], &env);
    assert_eq!(out.code, 1);
    let failure = format!("{BANNER}  ✘ Could not connect to postgres 127.0.0.1:1/d (");
    assert!(out.stderr.starts_with(&failure), "{}", out.stderr);
    assert!(out.stderr.ends_with("ms)\n"), "{}", out.stderr);
    // The reason, on one line of its own.
    let reason = out
        .stdout
        .strip_prefix("  ")
        .and_then(|s| s.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("{:?}", out.stdout));
    assert!(!reason.is_empty() && !reason.contains('\n'), "{reason:?}");
}

#[test]
fn test_reports_a_configuration_error_and_exits_1() {
    let cases: [(&[(&str, &str)], &str); 3] = [
        (&[], NO_DATABASE),
        (
            &[("DB_DRIVER", "postgres")],
            "host is required (set DB_HOST, or use DB_DSN_CMD)",
        ),
        (
            &[
                ("DB_DRIVER", "postgres"),
                ("DB_DSN_CMD", "echo oops >&2; exit 3"),
            ],
            "dsn_cmd for default: Command failed: /bin/sh -c echo oops >&2; exit 3\noops\n: oops",
        ),
    ];
    for (env, message) in cases {
        let mut env = env.to_vec();
        env.push(("DB_AUDIT_DISABLED", "true"));
        let out = run_env(&["test"], &env);
        assert_eq!(out.code, 1, "{env:?}");
        assert_eq!(out.stdout, "", "{env:?}");
        assert_eq!(out.stderr, format!("{BANNER}  ✘ {message}\n"), "{env:?}");
    }
}

/// It only reads the Keychain.
#[test]
fn keychain_test_refuses_a_name_that_is_not_stored() {
    let out = run(&["keychain", "test", "zzz-nonexistent"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, "");
    assert_eq!(
        out.stderr,
        format!(
            "{BANNER}  ✘ no stored connection named \"zzz-nonexistent\" (list them with: db-mcp keychain list)\n"
        )
    );
}

const INVALID_NAME: &str = "invalid name: use letters, digits, dot, dash or underscore only";
const NAME_LABEL: &str = "  ? Connection name (stored as db-mcp/<name>) ";

// Each of these stops before it reads the Keychain, let alone writes to it.

#[test]
fn keychain_add_refuses_an_invalid_name() {
    let out = run_piped(&["keychain", "add"], "bad name!\n");
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, NAME_LABEL);
    assert_eq!(out.stderr, format!("{BANNER}  ✘ {INVALID_NAME}\n"));
    for args in [
        &["keychain", "add", "bad name!"],
        &["keychain", "update", "bad name!"],
    ] {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(
            out.stderr,
            format!("{BANNER}  ✘ {INVALID_NAME}\n"),
            "{args:?}"
        );
    }
}

/// The TypeScript build asked again forever here.
#[test]
fn keychain_add_fails_when_input_ends_before_every_answer() {
    let out = run(&["keychain", "add"]);
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, NAME_LABEL);
    assert_eq!(
        out.stderr,
        format!("{BANNER}  ✘ input ended before every question was answered\n")
    );
}

#[test]
fn keychain_rename_and_delete_report_errors_on_stderr() {
    let cases: [(&[&str], &str); 3] = [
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
            "no stored connection named \"has space\"",
        ),
    ];
    for (args, message) in cases {
        let out = run(args);
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(out.stderr, format!("{BANNER}  ✘ {message}\n"), "{args:?}");
    }
}

const NO_DATABASE: &str = "no database configured: set DB_DRIVER plus either DB_DSN_CMD (a command yielding the full connection string) or DB_HOST/DB_USER/DB_NAME in this project's .mcp.json env";

/// The DB_* variables of a valid configuration whose database is never
/// reached.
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

    // Input that ends at once is a client that went away.
    let output = db_mcp(&[])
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
    assert_eq!(out.stderr, format!("{BANNER}  ✘ {NO_DATABASE}\n"));

    let output = db_mcp(&["serve"])
        .envs(SERVER_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("db-mcp runs");
    let out = outcome(output);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, BANNER);
}
