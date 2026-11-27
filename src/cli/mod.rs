//! The `db-mcp` command line: how a launch is routed, the registered
//! command tree, and what each command prints.

pub mod help;
pub mod keychain;
pub mod logger;
pub mod probe;
pub mod prompt;
pub mod style;

use std::ffi::OsString;

use anyhow::Result;
use clap::{Arg, ArgAction, ArgMatches, ColorChoice, Command};

use self::keychain::MacKeychain;
use self::logger::Console;
use self::probe::{LiveProber, probe_connection, report_probe};
use self::prompt::Prompter;
use self::style::{Style, help_width, stderr_is_tty, stdout_is_tty};
use crate::config::load_config_from_env;
use crate::connection::Connection;
use crate::errors::error_message;

/// What a launch of db-mcp is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Serve MCP over stdio.
    Server,
    /// Run the command line.
    Cli,
}

/// An MCP client launches db-mcp with no arguments and a piped stdin; that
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

/// The `help` command at the root and, hidden, under `keychain`.
const HELP: &str = "help";
const HELP_ABOUT: &str = "display help for command";

/// Printed after an argument error, as commander's showHelpAfterError did.
const ERROR_HINT: &str = "(run 'db-mcp' with no arguments for the full command list)";

/// The registered command tree, the commands and descriptions of the
/// TypeScript build's src/cli/index.ts. Help and version are plain flags,
/// and `help` a plain subcommand, so that [`run`] decides what they print
/// and where, as commander did.
pub fn command() -> Command {
    let keychain = subcommand(
        "keychain",
        "Manage connection secrets in the macOS Keychain",
    )
    .subcommands([
        on_one_connection("add", "Store a new connection's DSN under db-mcp/<name>"),
        on_one_connection(
            "update",
            "Re-enter an existing connection's credentials (rotation)",
        ),
        subcommand("list", "List stored connection names"),
        subcommand(
            "rename",
            "Rename a stored connection, e.g. one you typed wrong",
        )
        .arg(optional("old"))
        .arg(optional("new")),
        on_one_connection(
            "test",
            "Connect using a stored connection and report the result",
        ),
        on_one_connection("delete", "Remove a stored connection"),
        help_subcommand().hide(true),
    ]);

    without_builtins(Command::new("db-mcp"))
        .bin_name("db-mcp")
        .about(ABOUT)
        .arg(global_flag("version", 'V', "output the version number"))
        .arg(global_flag("help", 'h', HELP_ABOUT))
        .subcommands([
            subcommand(
                "test",
                "Connect using the DB_* variables in the environment",
            ),
            subcommand("serve", "Serve MCP over stdio — what an MCP client runs"),
            keychain,
            help_subcommand(),
        ])
}

/// Turns off clap's own help and version handling and its colours.
fn without_builtins(cmd: Command) -> Command {
    cmd.color(ColorChoice::Never)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
}

fn subcommand(name: &'static str, about: &'static str) -> Command {
    without_builtins(Command::new(name)).about(about)
}

/// A keychain action on one stored connection, named by an optional `[name]`.
fn on_one_connection(name: &'static str, about: &'static str) -> Command {
    subcommand(name, about).arg(optional("name"))
}

fn optional(id: &'static str) -> Arg {
    Arg::new(id).required(false)
}

fn global_flag(id: &'static str, short: char, help: &'static str) -> Arg {
    Arg::new(id)
        .short(short)
        .long(id)
        .action(ArgAction::SetTrue)
        .global(true)
        .help(help)
}

/// `help [command]...`: help for the command the path names.
fn help_subcommand() -> Command {
    subcommand(HELP, HELP_ABOUT).arg(optional("command").num_args(1..))
}

/// Which stream a help text goes to.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// Runs the command line on `args` (the program name first) and returns the
/// exit code. Exit codes and the stream each text goes to are commander's.
pub fn run(args: Vec<OsString>) -> i32 {
    let mut console = Console::stdio();
    console.banner(crate::VERSION);

    // Typing `db-mcp` to see what it does is not an error.
    if args.len() <= 1 {
        print_help(&mut console, &[], Stream::Stdout);
        return 0;
    }

    let matches = match command().try_get_matches_from(&args) {
        Ok(matches) => matches,
        Err(err) => {
            let mut text = err.render().to_string();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            console.write_err(&format!("{text}{ERROR_HINT}\n"));
            return 1;
        }
    };

    // Global flags are propagated, so the root sees them wherever they were
    // given.
    if matches.get_flag("version") {
        console.write_out(&format!("{}\n", crate::VERSION));
        return 0;
    }
    let path = subcommand_path(&matches);
    let names: Vec<&str> = path.iter().map(|(name, _)| *name).collect();
    // commander's help command ignored options, --help included.
    if matches.get_flag("help") && names.last() != Some(&HELP) {
        print_help(&mut console, &names, Stream::Stdout);
        return 0;
    }

    match names.as_slice() {
        // No command, e.g. `db-mcp --`: a usage error.
        [] => {
            print_help(&mut console, &[], Stream::Stderr);
            1
        }
        [HELP] => help_command(&mut console, &[], operands(path[0].1)),
        ["keychain"] => {
            print_help(&mut console, &["keychain"], Stream::Stderr);
            1
        }
        ["keychain", HELP] => help_command(&mut console, &["keychain"], operands(path[1].1)),
        ["serve"] => serve_command(&mut console),
        ["test"] => {
            let result = test_environment(&mut console);
            exit_code(&mut console, result)
        }
        ["keychain", action] => keychain_command(&mut console, action, path[1].1),
        _ => unreachable!("clap matches only the registered commands"),
    }
}

/// `test`: probes the connection the DB_* variables in the environment
/// describe, so a project's .mcp.json can be debugged directly. `Ok(false)`
/// means the probe failed.
fn test_environment(console: &mut Console) -> Result<bool> {
    let conn = Connection::new(load_config_from_env()?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let dsn = conn.resolve_dsn().await?;
        anyhow::Ok(probe_connection(conn.cfg(), &dsn).await)
    })?;
    report_probe(console, &result);
    Ok(result.ok)
}

/// 0 when a command succeeded; 1 when its connection test failed, or when
/// it failed, printing the error on one line.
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

/// `serve`: the MCP server, forced. An error is printed on one line and
/// exits 1.
fn serve_command(console: &mut Console) -> i32 {
    match crate::server::run_server_blocking() {
        Ok(()) => 0,
        Err(e) => {
            console.error(&error_message(&e));
            1
        }
    }
}

/// Runs `keychain <action>` on the login Keychain, reading answers from
/// stdin. A failed connection test exits 1; an error is printed on one line
/// and exits 1.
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
        "list" => {
            keychain::list_stored(&store, console);
            Ok(true)
        }
        "rename" => ran(keychain::rename_stored(
            &store,
            p,
            console,
            arg("old"),
            arg("new"),
        )),
        "test" => keychain::test_stored(&store, &prober, p, console, arg("name")),
        "delete" => ran(keychain::delete_stored(&store, p, console, arg("name"))),
        _ => unreachable!("clap matches only the registered keychain actions"),
    };
    exit_code(console, result)
}

/// The subcommands that were given, outermost first, with their matches.
fn subcommand_path(matches: &ArgMatches) -> Vec<(&str, &ArgMatches)> {
    let mut path = Vec::new();
    let mut current = matches;
    while let Some((name, sub)) = current.subcommand() {
        path.push((name, sub));
        current = sub;
    }
    path
}

/// The command path given to a `help` command.
fn operands(matches: &ArgMatches) -> Vec<String> {
    matches
        .get_many::<String>("command")
        .map(|values| values.cloned().collect())
        .unwrap_or_default()
}

/// `help` under the command at `parent`: with no operand, the parent's help;
/// with operands naming one of its commands, that command's help, following
/// the path as far as it names commands; otherwise the parent's help as a
/// usage error.
fn help_command(console: &mut Console, parent: &[&str], operands: Vec<String>) -> i32 {
    let Some((first, rest)) = operands.split_first() else {
        print_help(console, parent, Stream::Stdout);
        return 0;
    };
    let tree = command();
    let mut path = parent.to_vec();
    if find_command(&tree, &path, first).is_none() {
        print_help(console, parent, Stream::Stderr);
        return 1;
    }
    path.push(first);
    for operand in rest {
        if find_command(&tree, &path, operand).is_none() {
            break;
        }
        path.push(operand);
    }
    print_help(console, &path, Stream::Stdout);
    0
}

/// The command `name` under the command at `path`. `help` is not a command
/// to show help for: commander's help command was not a registered one.
fn find_command<'a>(tree: &'a Command, path: &[&str], name: &str) -> Option<&'a Command> {
    if name == HELP {
        return None;
    }
    path.iter()
        .try_fold(tree, |cmd, step| cmd.find_subcommand(step))?
        .find_subcommand(name)
}

/// The overview for the root, or clap's help for the command at `path`.
fn print_help(console: &mut Console, path: &[&str], stream: Stream) {
    let (is_tty, fd) = match stream {
        Stream::Stdout => (stdout_is_tty(), 1),
        Stream::Stderr => (stderr_is_tty(), 2),
    };
    let text = if path.is_empty() {
        help::overview(&command(), Style::help(is_tty), help_width(is_tty, fd))
    } else {
        subcommand_help(path)
    };
    match stream {
        Stream::Stdout => console.write_out(&text),
        Stream::Stderr => console.write_err(&text),
    }
}

/// clap's help for the command at `path`, a path of registered commands.
fn subcommand_help(path: &[&str]) -> String {
    let mut tree = command();
    tree.build();
    let mut cmd = &mut tree;
    for name in path {
        cmd = cmd
            .find_subcommand_mut(name)
            .expect("help is only shown for registered commands");
    }
    cmd.render_help().to_string()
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
