//! The `db-mcp` binary: decides whether this launch serves MCP or runs the
//! command line, and hands over to the library.

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;

use db_mcp::cli::{self, Mode};
use db_mcp::errors::error_message;
use db_mcp::server::run_server_blocking;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    match cli::mode(args.len().saturating_sub(1), std::io::stdin().is_terminal()) {
        Mode::Server => {
            let code = match run_server_blocking() {
                Ok(()) => 0,
                Err(e) => {
                    let line = format!("db-mcp: {}\n", error_message(&e));
                    let _ = std::io::stderr().write_all(line.as_bytes());
                    1
                }
            };
            // Nothing may keep the process alive once serving is over.
            std::process::exit(code);
        }
        Mode::Cli => std::process::exit(cli::run(args)),
    }
}
