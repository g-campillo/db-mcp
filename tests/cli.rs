//! The `db-mcp` binary end to end: for each invocation, the exit code and
//! what reached stdout and stderr. Every case was first run against the
//! TypeScript build.

use std::process::{Command, Stdio};

use db_mcp::cli::{self, help, style::Style};

const BANNER: &str = "\n  db-mcp v1.0.0\n\n";
const HINT: &str = "(run 'db-mcp' with no arguments for the full command list)\n";

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Runs db-mcp with `args`, stdin from `stdin` and an environment holding
/// only HOME and PATH, so no colour or terminal setting leaks in.
fn run_with(args: &[&str], stdin: Stdio) -> Outcome {
    let mut command = Command::new(env!("CARGO_BIN_EXE_db-mcp"));
    command.args(args).env_clear().stdin(stdin);
    for key in ["HOME", "PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = command.output().expect("db-mcp runs");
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

#[test]
fn commands_not_yet_ported_fail_with_a_stub_error() {
    let cases: [&[&str]; 9] = [
        &["test"],
        &["serve"],
        &["keychain", "add"],
        &["keychain", "update", "x"],
        &["keychain", "list"],
        &["keychain", "rename", "a", "b"],
        &["keychain", "test"],
        &["keychain", "delete", "x"],
        &["keychain", "add", "x"],
    ];
    for args in cases {
        let out = run(args);
        let command: Vec<&str> = args
            .iter()
            .copied()
            .take_while(|a| !matches!(*a, "x" | "a" | "b"))
            .collect();
        assert_eq!(out.code, 1, "{args:?}");
        assert_eq!(out.stdout, "", "{args:?}");
        assert_eq!(
            out.stderr,
            format!(
                "{BANNER}  ✘ db-mcp {} is not available in this build yet\n",
                command.join(" ")
            ),
            "{args:?}"
        );
    }
}

#[test]
fn a_bare_launch_on_a_pipe_is_server_mode() {
    let out = run_with(&[], Stdio::piped());
    assert_eq!(out.code, 1);
    assert_eq!(out.stdout, "");
    assert_eq!(
        out.stderr,
        "db-mcp: MCP server mode is not available in this build yet\n"
    );
}
