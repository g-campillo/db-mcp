//! Integration harness: launches db-mcp over stdio as a real MCP client and
//! exercises every tool against a live database. The port of smoke.ts.
//!
//!   smoke [path-to-db-mcp]
//!
//! The path defaults to the db-mcp binary next to this one, so
//! `target/release/smoke` runs `target/release/db-mcp`. The child inherits
//! the caller's DB_* environment and stderr. Set DB_DSN (or DB_DSN_CMD) to
//! exercise the full-DSN path; otherwise use the discrete DB_HOST/DB_USER/
//! DB_NAME fields.
//!
//! Prerequisites: a widgets(id, name) table and a connection granting
//! read,create but NOT delete; the delete/drop steps assert denial.

use std::path::PathBuf;
use std::process::{ExitCode, Stdio};

use anyhow::{Context as _, Result};
use db_mcp::cli::logger::Console;
use db_mcp::js::{is_js_whitespace, utf16_len};
use rmcp::ServiceExt as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject,
};
use rmcp::transport::TokioChildProcess;
use serde_json::Value;
use tokio::process::Command;

struct Step {
    label: &'static str,
    tool: &'static str,
    /// The tool's arguments, all of them strings.
    args: &'static [(&'static str, &'static str)],
    /// true => the permission gate is expected to deny it
    want_err: bool,
    /// Some => output must contain this substring, compared
    /// case-insensitively because Oracle reports identifiers in upper case.
    want_text: Option<&'static str>,
    /// Extra structural check; returns a failure reason, or None when happy.
    assert: Option<fn(&Value) -> Option<String>>,
}

/// A plan, not the query's own rows. Each engine names its plan columns
/// differently, but none of them returns the selected column, so if `id`
/// comes back, the statement was executed instead of explained. That is
/// exactly what SQL Server did until `explain` switched from `query` to
/// `batch`.
fn looks_like_a_plan(parsed: &Value) -> Option<String> {
    let columns: Vec<&str> = parsed
        .get("columns")
        .and_then(Value::as_array)
        .map(|columns| columns.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if columns.is_empty() {
        return Some("explain returned no columns".to_owned());
    }
    if columns.iter().any(|c| c.to_lowercase() == "id") {
        return Some(format!(
            "explain returned the query's own rows (columns: {})",
            columns.join(", ")
        ));
    }
    None
}

const STEPS: &[Step] = &[
    Step {
        label: "list_tables",
        tool: "list_tables",
        args: &[],
        want_err: false,
        want_text: Some("widgets"),
        assert: None,
    },
    Step {
        label: "describe widgets",
        tool: "describe_table",
        args: &[("table", "widgets")],
        want_err: false,
        want_text: Some("constraints"),
        assert: None,
    },
    Step {
        label: "search schema",
        tool: "search_schema",
        args: &[("pattern", "widg")],
        want_err: false,
        want_text: Some("widgets"),
        assert: None,
    },
    Step {
        label: "explain",
        tool: "explain",
        args: &[("sql", "SELECT id FROM widgets")],
        want_err: false,
        want_text: None,
        assert: Some(looks_like_a_plan),
    },
    Step {
        label: "read",
        tool: "query",
        args: &[("sql", "SELECT id, name FROM widgets ORDER BY id")],
        want_err: false,
        want_text: None,
        assert: None,
    },
    Step {
        label: "create (insert)",
        tool: "query",
        args: &[("sql", "INSERT INTO widgets (id, name) VALUES (99, 'smoke')")],
        want_err: false,
        want_text: None,
        assert: None,
    },
    Step {
        label: "read after insert",
        tool: "query",
        args: &[("sql", "SELECT id, name FROM widgets ORDER BY id")],
        want_err: false,
        want_text: Some("smoke"),
        assert: None,
    },
    Step {
        label: "db error surfaces cleanly",
        tool: "query",
        args: &[("sql", "SELECT * FROM no_such_widget")],
        want_err: true,
        want_text: None,
        assert: None,
    },
    Step {
        label: "delete (should be denied)",
        tool: "query",
        args: &[("sql", "DELETE FROM widgets WHERE id = 99")],
        want_err: true,
        want_text: None,
        assert: None,
    },
    Step {
        label: "unfiltered delete (should be denied)",
        tool: "query",
        args: &[("sql", "DELETE FROM widgets")],
        want_err: true,
        want_text: None,
        assert: None,
    },
    Step {
        label: "drop (should be denied)",
        tool: "query",
        args: &[("sql", "DROP TABLE widgets")],
        want_err: true,
        want_text: None,
        assert: None,
    },
    Step {
        label: "multi-statement (should be denied)",
        tool: "query",
        args: &[("sql", "SELECT 1; DROP TABLE widgets")],
        want_err: true,
        want_text: None,
        assert: None,
    },
];

#[tokio::main]
async fn main() -> ExitCode {
    let mut console = Console::stdio();
    match run(&mut console).await {
        Ok(0) => {
            console.plain("ALL OK");
            ExitCode::SUCCESS
        }
        Ok(fails) => {
            console.write_err(&format!(
                "SMOKE FAIL: {fails} step(s) did not behave as expected\n"
            ));
            ExitCode::FAILURE
        }
        Err(err) => {
            console.write_err(&format!("SMOKE FAIL: {err:#}\n"));
            ExitCode::FAILURE
        }
    }
}

/// Runs every step against the server and returns how many of them did not
/// behave as expected.
async fn run(console: &mut Console) -> Result<usize> {
    let entry = match std::env::args_os().nth(1) {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .context("cannot locate the smoke binary")?
            .with_file_name("db-mcp"),
    };

    let (transport, _) = TokioChildProcess::builder(Command::new(&entry))
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("cannot start {}", entry.display()))?;

    let client_config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("smoke", "0.1.0"),
    );
    let client = client_config.serve(transport).await?;

    let tools = client.list_tools(None).await?;
    let names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    console.plain(&format!("tools: {}", names.join(" ")));

    let mut fails = 0;
    for step in STEPS {
        let (text, is_error) = match client.call_tool(call(step.tool, step.args)).await {
            Ok(res) => (text_of(&res), res.is_error == Some(true)),
            Err(err) => {
                console.plain(&format!("  [TRANSPORT-ERR] {}: {err}", step.label));
                fails += 1;
                continue;
            }
        };

        let mut status = "OK".to_owned();
        if is_error != step.want_err {
            status = "UNEXPECTED".to_owned();
            fails += 1;
        } else if let Some(want) = step
            .want_text
            .filter(|want| !text.to_lowercase().contains(&want.to_lowercase()))
        {
            status = format!("MISSING {want}");
            fails += 1;
        } else if let Some(assert) = step.assert.filter(|_| !step.want_err) {
            let parsed: Value = serde_json::from_str(&text)
                .with_context(|| format!("{} did not return JSON", step.label))?;
            if let Some(reason) = assert(&parsed) {
                status = format!("ASSERT: {reason}");
                fails += 1;
            }
        }
        console.plain(&format!(
            "  [{status}] {} -> {}",
            step.label,
            trunc(&text, 240)
        ));
    }

    // Leave the table as we found it, so the harness is re-runnable.
    let _ = client
        .call_tool(call("query", &[("sql", "SELECT 1")]))
        .await;

    client.cancel().await?;

    Ok(fails)
}

/// A `tools/call` of `tool` with string arguments.
fn call(tool: &'static str, args: &[(&str, &str)]) -> CallToolRequestParams {
    let arguments: JsonObject = args
        .iter()
        .map(|&(name, value)| (name.to_owned(), Value::from(value)))
        .collect();
    CallToolRequestParams::new(tool).with_arguments(arguments)
}

/// The text of a result: its text content blocks, joined.
fn text_of(res: &CallToolResult) -> String {
    res.content
        .iter()
        .filter_map(|c| c.as_text())
        .map(|c| c.text.as_str())
        .collect()
}

/// `s` with each run of JavaScript whitespace made one space, cut to `n`
/// UTF-16 code units, as JavaScript's length counts, followed by `…` when it
/// is longer.
fn trunc(s: &str, n: usize) -> String {
    let mut flat = String::with_capacity(s.len());
    let mut in_whitespace = false;
    for c in s.chars() {
        if !is_js_whitespace(c) {
            flat.push(c);
            in_whitespace = false;
        } else if !in_whitespace {
            flat.push(' ');
            in_whitespace = true;
        }
    }
    if utf16_len(&flat) <= n {
        return flat;
    }
    let mut cut = String::with_capacity(flat.len());
    let mut units = 0;
    for c in flat.chars() {
        let width = c.len_utf16();
        if units + width > n {
            // JavaScript's slice kept the first half of this surrogate pair,
            // which Node printed as U+FFFD.
            if units < n {
                cut.push('\u{fffd}');
            }
            break;
        }
        cut.push(c);
        units += width;
    }
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn trunc_collapses_each_run_of_javascript_whitespace_to_one_space() {
        assert_eq!(trunc("a \t\n b", 240), "a b");
        assert_eq!(
            trunc("\n{\n  \"columns\": []\n}", 240),
            " { \"columns\": [] }"
        );
        // U+FEFF is JavaScript whitespace; U+0085 is not.
        assert_eq!(trunc("a\u{feff}\u{a0}b", 240), "a b");
        assert_eq!(trunc("a\u{85}b", 240), "a\u{85}b");
    }

    #[test]
    fn trunc_cuts_past_the_limit_and_adds_an_ellipsis() {
        let exactly = "x".repeat(240);
        assert_eq!(trunc(&exactly, 240), exactly);
        let longer = format!("{exactly}y");
        assert_eq!(trunc(&longer, 240), format!("{exactly}…"));
        // The limit applies after collapsing.
        let spaced = format!("{}{}", "x".repeat(239), " ".repeat(10));
        assert_eq!(trunc(&spaced, 240), format!("{} ", "x".repeat(239)));
    }

    /// The limit counts UTF-16 code units, as JavaScript's length did. A cut
    /// through a surrogate pair left half of it, which Node printed as U+FFFD.
    #[test]
    fn trunc_counts_utf16_code_units() {
        let emoji = "\u{1f600}".repeat(120);
        assert_eq!(trunc(&emoji, 240), emoji);
        let more = format!("{emoji}z");
        assert_eq!(trunc(&more, 240), format!("{emoji}…"));
        let split = format!("{}\u{1f600}b", "a".repeat(239));
        assert_eq!(trunc(&split, 240), format!("{}\u{fffd}…", "a".repeat(239)));
    }

    #[test]
    fn looks_like_a_plan_rejects_a_result_without_columns() {
        let reason = Some("explain returned no columns".to_owned());
        assert_eq!(
            looks_like_a_plan(&json!({"columns": [], "rows": []})),
            reason
        );
        assert_eq!(looks_like_a_plan(&json!({"rows": []})), reason);
    }

    #[test]
    fn looks_like_a_plan_rejects_the_querys_own_rows_in_any_case() {
        assert_eq!(
            looks_like_a_plan(&json!({"columns": ["id"], "rows": [[1]]})),
            Some("explain returned the query's own rows (columns: id)".to_owned())
        );
        assert_eq!(
            looks_like_a_plan(&json!({"columns": ["ID", "NAME"]})),
            Some("explain returned the query's own rows (columns: ID, NAME)".to_owned())
        );
    }

    #[test]
    fn looks_like_a_plan_accepts_a_plan() {
        assert_eq!(looks_like_a_plan(&json!({"columns": ["QUERY PLAN"]})), None);
        let showplan = json!({"columns": ["StmtText", "StmtId", "NodeId", "Parent"]});
        assert_eq!(looks_like_a_plan(&showplan), None);
        assert_eq!(
            looks_like_a_plan(&json!({"columns": ["PLAN_TABLE_OUTPUT"]})),
            None
        );
    }
}
