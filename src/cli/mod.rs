//! The `db-mcp` command line: launch mode routing, clap command tree, and
//! subcommand dispatch.

pub mod doctor;
pub mod help;
pub mod keychain;
pub mod logger;
pub mod probe;
pub mod prompt;
pub mod style;

use std::ffi::OsString;

use anyhow::Result;
use clap::{Arg, ArgMatches, Command, error::ErrorKind};

use self::keychain::MacKeychain;
use self::logger::Console;
use self::probe::{LiveProber, probe_connection, report_probe};
use self::prompt::Prompter;
use crate::config::load_config_from_env;
use crate::connection::Connection;
use crate::errors::error_message;

/// What a launch of `db-mcp` is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Serve MCP over stdio.
    Server,
    /// Run the command line.
    Cli,
}

/// An MCP client launches `db-mcp` with no arguments and a piped stdin; that
/// alone serves MCP.
pub fn mode(arg_count: usize, stdin_is_tty: bool) -> Mode {
    if arg_count == 0 && !stdin_is_tty {
        Mode::Server
    } else {
        Mode::Cli
    }
}

const ABOUT: &str = "MCP server that runs SQL against PostgreSQL, SQL Server or Oracle —\n\
                     one process, one database, with per-project permission gating.";

/// The registered clap command tree, using clap's built-in help, version,
/// colour and error handling while attaching the overview sections to the root
/// command's help.
pub fn command() -> Command {
    let keychain = Command::new("keychain")
        .about("Manage connection secrets in the macOS Keychain")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands([
            on_one_connection("add", "Store a new connection's DSN under db-mcp/<name>"),
            on_one_connection(
                "update",
                "Update an existing connection (prefills fields, rotates password)",
            ),
            Command::new("list").about("List stored connection names"),
            Command::new("rename")
                .about("Rename a stored connection")
                .arg(optional("old"))
                .arg(optional("new")),
            on_one_connection(
                "test",
                "Connect using a stored connection and report the result",
            ),
            on_one_connection("delete", "Remove a stored connection"),
        ]);

    Command::new("db-mcp")
        .bin_name("db-mcp")
        .version(crate::VERSION)
        .propagate_version(true)
        .about(ABOUT)
        .after_help(help::epilogue())
        .subcommands([
            Command::new("doctor").about(
                "Check config, permissions, credentials, database connectivity and audit log",
            ),
            Command::new("test").about("Connect using the DB_* variables in the environment"),
            Command::new("serve").about("Serve MCP over stdio — what an MCP client runs"),
            keychain,
        ])
}

/// A keychain action on one stored connection, named by an optional `[name]`.
fn on_one_connection(name: &'static str, about: &'static str) -> Command {
    Command::new(name).about(about).arg(optional("name"))
}

fn optional(id: &'static str) -> Arg {
    Arg::new(id).required(false)
}

/// Runs the command line on `args` (program name first) and returns the exit
/// code.
pub fn run(args: Vec<OsString>) -> i32 {
    // Typing `db-mcp` in a terminal with no arguments prints the full help and
    // exits 0.
    if args.len() <= 1 {
        let _ = command().print_help();
        return 0;
    }

    let matches = match command().try_get_matches_from(&args) {
        Ok(matches) => matches,
        Err(err) => {
            let _ = err.print();
            return match err.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => err.exit_code(),
            };
        }
    };

    let Some((name, sub)) = matches.subcommand() else {
        // e.g. `db-mcp --` with no subcommand: usage error.
        let mut cmd = command();
        let _ = cmd.write_help(&mut std::io::stderr());
        return 2;
    };

    let mut console = Console::stdio();
    console.banner(crate::VERSION);

    match name {
        "doctor" => i32::from(!doctor::run_doctor_from_env(&mut console)),
        "serve" => serve_command(&mut console),
        "test" => {
            let result = test_environment(&mut console);
            exit_code(&mut console, result)
        }
        "keychain" => {
            let (action, action_args) = sub.subcommand().expect("keychain requires a subcommand");
            keychain_command(&mut console, action, action_args)
        }
        _ => unreachable!("clap matches only registered commands"),
    }
}

/// `test`: probes the connection described by the `DB_*` variables in the
/// environment. `Ok(false)` means the probe failed.
fn test_environment(console: &mut Console) -> Result<bool> {
    let conn = Connection::new(load_config_from_env()?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(interruptible(async {
        let dsn = conn.resolve_dsn().await?;
        anyhow::Ok(probe_connection(conn.cfg(), &dsn).await)
    }));
    runtime.shutdown_background();
    let result = result?;
    report_probe(console, &result);
    Ok(result.ok)
}

/// Credential helpers run in their own process groups. On interruption drop
/// the resolution future so it can terminate its group before the CLI exits.
async fn interruptible<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = int.recv() => anyhow::bail!("interrupted"),
        _ = term.recv() => anyhow::bail!("terminated"),
        result = work => result,
    }
}

/// 0 when a command succeeded; 1 when a probe or command failed (printing the
/// error on stderr).
fn exit_code(console: &mut Console, result: Result<bool>) -> i32 {
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            console.error(&error_message(&e));
            1
        }
    }
}

/// `serve`: forces MCP stdio server mode.
fn serve_command(console: &mut Console) -> i32 {
    match crate::server::run_server_blocking() {
        Ok(()) => 0,
        Err(e) => {
            console.error(&error_message(&e));
            1
        }
    }
}

/// Runs `keychain <action>` on the login Keychain.
fn keychain_command(console: &mut Console, action: &str, args: &ArgMatches) -> i32 {
    let store = MacKeychain;
    let prober = LiveProber;
    let mut prompter = Prompter::stdin();
    let p = &mut prompter;
    let arg = |id: &str| args.get_one::<String>(id).map(String::as_str);
    let ran = |result: Result<()>| result.map(|()| true);
    let result = match action {
        "add" => ran(keychain::store_connection(
            &store,
            &prober,
            p,
            console,
            arg("name"),
            false,
        )),
        "update" => ran(keychain::store_connection(
            &store,
            &prober,
            p,
            console,
            arg("name"),
            true,
        )),
        "list" => ran(keychain::list_stored(&store, console)),
        "rename" => ran(keychain::rename_stored(
            &store,
            p,
            console,
            arg("old"),
            arg("new"),
        )),
        "test" => keychain::test_stored(&store, &prober, p, console, arg("name")),
        "delete" => ran(keychain::delete_stored(&store, p, console, arg("name"))),
        _ => unreachable!("clap matches only registered keychain actions"),
    };
    exit_code(console, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_launch_on_a_pipe_serves_mcp() {
        assert_eq!(mode(0, false), Mode::Server);
        assert_eq!(mode(0, true), Mode::Cli);
        assert_eq!(mode(1, false), Mode::Cli);
        assert_eq!(mode(1, true), Mode::Cli);
    }

    #[test]
    fn command_tree_passes_clap_checks() {
        command().debug_assert();
    }
}
