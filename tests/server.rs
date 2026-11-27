//! The MCP server end to end: the `db-mcp` binary launched as an MCP client
//! launches it, no arguments and a piped stdin, and spoken to in JSON-RPC.
//! Hermetic: the configured database is on port 1, which refuses
//! connections, and auditing is off. Every expected reply was first seen
//! from the TypeScript server under the same environment.

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a reply may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the server may take to exit once told to.
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// A running server and the lines it has written to stdout.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    _home: tempfile::TempDir,
}

impl Server {
    fn start() -> Self {
        // An empty HOME: no stale global config to warn about.
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_db-mcp"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs([
                ("DB_DRIVER", "postgres"),
                ("DB_HOST", "127.0.0.1"),
                ("DB_PORT", "1"),
                ("DB_USER", "u"),
                ("DB_NAME", "d"),
                ("DB_PERMISSIONS", "read,create"),
                ("DB_AUDIT_DISABLED", "true"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("db-mcp starts");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Server {
            stdin: child.stdin.take(),
            child,
            lines,
            _home: home,
        }
    }

    /// A server that has been through the initialize handshake.
    fn initialized() -> Self {
        let mut server = Self::start();
        server.initialize();
        server
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{message}").expect("the request is written");
    }

    /// Sends a request and returns the reply with its id. Every line on the
    /// way must be JSON.
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|e| panic!("no reply to {method} #{id}: {e}"));
            let reply = parse(&line);
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let reply = self.request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        reply
    }

    fn call_tool(&mut self, id: u64, params: Value) -> Value {
        self.request(id, "tools/call", params)
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("kill runs");
        assert!(status.success());
    }

    /// Waits for the server to exit, failing after [`EXIT_TIMEOUT`].
    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "db-mcp did not exit within {EXIT_TIMEOUT:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The stdout lines not read yet, once the server has exited.
    fn rest_of_stdout(&self) -> Vec<String> {
        self.lines.iter().collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A stdout line as JSON; anything else on stdout breaks the protocol.
fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"))
}

#[test]
fn initialize_names_db_mcp_and_offers_tools() {
    let reply = Server::start().initialize();
    let result = &reply["result"];
    assert_eq!(
        result["serverInfo"],
        json!({"name": "db-mcp", "version": "1.0.0"})
    );
    assert_eq!(
        result["capabilities"],
        json!({"tools": {"listChanged": true}})
    );
    assert_eq!(result["protocolVersion"], "2025-06-18");
}

#[test]
fn tools_list_is_the_typescript_list() {
    let mut server = Server::initialized();
    let reply = server.request(2, "tools/list", json!({}));
    let tools = serde_json::to_string(&reply["result"]["tools"]).unwrap();
    assert_eq!(tools, include_str!("fixtures/tools_list.json").trim_end());
}

#[test]
fn an_unknown_tool_is_a_json_rpc_error() {
    let mut server = Server::initialized();
    let reply = server.call_tool(3, json!({"name": "nope", "arguments": {}}));
    assert_eq!(
        reply["error"],
        json!({"code": -32602, "message": "Tool nope not found"})
    );
    assert!(reply.get("result").is_none());
}

#[test]
fn invalid_arguments_are_an_error_result() {
    let mut server = Server::initialized();
    let reply = server.call_tool(4, json!({"name": "query"}));
    assert_eq!(
        reply["result"],
        json!({
            "content": [{
                "type": "text",
                "text": "Input validation error: Invalid arguments for tool query: sql: Invalid input: expected string, received undefined"
            }],
            "isError": true
        })
    );
}

#[test]
fn a_refused_connection_is_an_error_result() {
    let mut server = Server::initialized();
    let reply = server.call_tool(5, json!({"name": "list_tables", "arguments": {}}));
    let result = &reply["result"];
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("connection \"default\" unavailable: "),
        "{text}"
    );
}

#[test]
fn closing_stdin_ends_the_server_with_exit_0_and_only_json_on_stdout() {
    let mut server = Server::initialized();
    server.request(2, "tools/list", json!({}));
    server.call_tool(3, json!({"name": "nope"}));
    server.call_tool(4, json!({"name": "list_tables"}));
    server.close_stdin();
    assert_eq!(server.wait_for_exit().code(), Some(0));
    for line in server.rest_of_stdout() {
        parse(&line);
    }
}

#[test]
fn input_that_ends_before_initialize_exits_0() {
    let mut server = Server::start();
    server.close_stdin();
    assert_eq!(server.wait_for_exit().code(), Some(0));
    assert!(server.rest_of_stdout().is_empty());
}

#[test]
fn sigterm_and_sigint_end_the_server_with_exit_0() {
    for name in ["TERM", "INT"] {
        let mut server = Server::initialized();
        server.signal(name);
        assert_eq!(server.wait_for_exit().code(), Some(0), "SIG{name}");
    }
}

#[test]
fn a_signal_before_initialize_exits_0() {
    let mut server = Server::start();
    // Let it get as far as waiting for the handshake.
    thread::sleep(Duration::from_millis(200));
    server.signal("TERM");
    assert_eq!(server.wait_for_exit().code(), Some(0));
}
