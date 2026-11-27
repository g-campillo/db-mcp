//! The `db-mcp` binary: decides whether this launch serves MCP or runs the
//! command line, and hands over to the library.

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;

use db_mcp::cli::{self, Mode};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    match cli::mode(args.len().saturating_sub(1), std::io::stdin().is_terminal()) {
        Mode::Server => {
            let _ = std::io::stderr()
                .write_all(b"db-mcp: MCP server mode is not available in this build yet\n");
            std::process::exit(1);
        }
        Mode::Cli => std::process::exit(cli::run(args)),
    }
}
