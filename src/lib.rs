//! db-mcp: an MCP server that runs SQL against PostgreSQL, SQL Server or
//! Oracle, one database per process, with per-project permission gating.
//!
//! The library holds all of the logic. The `db-mcp` binary, src/main.rs, is
//! a thin entry point on top of it: it picks server or CLI mode from the
//! arguments and stdin ([`cli::mode`]) and hands over to the library.

pub mod audit;
pub mod cli;
pub mod config;
pub mod connection;
pub mod db;
pub mod drivers;
pub mod dsn;
pub mod duration;
pub mod errors;
pub mod json;
pub mod keychain;
pub mod paths;
pub mod permissions;
mod relationships;
pub mod server;
pub mod tools;

/// The db-mcp version, from Cargo.toml.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
