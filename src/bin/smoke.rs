//! MCP client for scripts/live.sh. Only connect to that script's disposable
//! loopback fixture; never inherit a project's DB_* settings or commands.

use std::env;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::transport::TokioChildProcess;
use rmcp::{Peer, RoleClient, ServiceExt as _};
use serde_json::{Value, json};
use tokio::process::Command;

struct Fixture {
    driver: &'static str,
    schema: &'static str,
    dsn: String,
    token: String,
}

impl Fixture {
    fn parse(args: &[String]) -> Result<Self> {
        let [engine, port, token] = args else {
            anyhow::bail!("run scripts/live.sh postgres|oracle|sqlserver");
        };
        let port: std::num::NonZeroU16 = port.parse().context("invalid Docker port")?;
        ensure!(
            token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid fixture token"
        );
        let (driver, schema, dsn) = match engine.as_str() {
            "postgres" => (
                "postgres",
                "public",
                format!("postgres://postgres:smoke@127.0.0.1:{port}/postgres"),
            ),
            "oracle" => (
                "oracle",
                "smoke",
                format!("oracle://smoke:smoke@127.0.0.1:{port}/FREEPDB1"),
            ),
            "sqlserver" => (
                "sqlserver",
                "dbo",
                format!("sqlserver://sa:Smoke!Passw0rd@127.0.0.1:{port}?database=master"),
            ),
            _ => anyhow::bail!("unsupported fixture"),
        };
        Ok(Self {
            driver,
            schema,
            dsn,
            token: token.clone(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let fixture = Fixture::parse(&env::args().skip(1).collect::<Vec<_>>())?;
    let mut server = Command::new(env::current_exe()?.with_file_name("db-mcp"));
    server
        .env_clear()
        .env("DB_DRIVER", fixture.driver)
        .env("DB_DSN", &fixture.dsn)
        .env("DB_PERMISSIONS", "read,create,delete")
        .env("DB_MAX_ROWS_AFFECTED", "1")
        .env("DB_AUDIT_DISABLED", "true")
        .kill_on_drop(true);
    let (transport, _) = TokioChildProcess::builder(server)
        .stderr(Stdio::inherit())
        .spawn()?;
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("smoke", env!("CARGO_PKG_VERSION")),
    );
    let client = config.serve(transport).await?;
    let result = tokio::time::timeout(Duration::from_secs(120), exercise(&client, &fixture)).await;
    client.cancel().await?;
    result.context("smoke timed out")??;
    println!("MCP smoke passed ({})", fixture.driver);
    Ok(())
}

type Client = Peer<RoleClient>;

async fn call(
    client: &Client,
    tool: &'static str,
    args: Value,
    expect_error: bool,
) -> Result<String> {
    let request = CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(args)?);
    let response = client.call_tool(request).await.context(tool)?;
    let text: String = response
        .content
        .iter()
        .filter_map(|c| c.as_text())
        .map(|c| c.text.as_str())
        .collect();
    ensure!(
        response.is_error == Some(true) || !expect_error,
        "{tool} unexpectedly succeeded"
    );
    ensure!(
        response.is_error != Some(true) || expect_error,
        "{tool} failed: {text}"
    );
    if !expect_error {
        let parsed: Value = serde_json::from_str(&text)?;
        ensure!(
            response.structured_content.as_ref() == Some(&parsed),
            "{tool} text and structured content disagree"
        );
    }
    Ok(text)
}

async fn query(client: &Client, args: Value) -> Result<Value> {
    let text = call(client, "query", args, false).await?;
    serde_json::from_str(&text).context("query did not return JSON")
}

fn has_label(result: &Value, label: &str) -> bool {
    matches!(result["rows"].as_array().map(Vec::as_slice), Some([row])
        if row["label"] == label || row["LABEL"] == label)
}

async fn exercise(client: &Client, fixture: &Fixture) -> Result<()> {
    let tools = client.list_all_tools().await?;
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    println!("tools: {}", names.join(" "));
    for tool in ["query", "explain", "find_relationships"] {
        ensure!(names.contains(&tool), "{tool} missing from tools/list");
    }
    let token = &fixture.token;
    // Check the per-run nonce before any write, explain or negative test.
    // Even a local port forwarded to a similarly named real DB must fail closed.
    let marker = query(
        client,
        json!({"sql": "SELECT label FROM gadgets WHERE id = 0"}),
    )
    .await?;
    ensure!(
        has_label(&marker, token),
        "wrong fixture; refusing to continue"
    );

    for (tool, args, expected) in [
        ("list_schemas", json!({}), fixture.schema),
        ("list_tables", json!({}), "widgets"),
        ("describe_table", json!({"table":"gadgets"}), "foreign_keys"),
        ("search_schema", json!({"pattern":"widg"}), "widgets"),
    ] {
        ensure!(names.contains(&tool), "{tool} missing from tools/list");
        let text = call(client, tool, args, false).await?;
        ensure!(
            text.to_ascii_lowercase().contains(expected),
            "{tool} missing {expected}: {text}"
        );
        println!("{tool} OK");
    }
    let relationship = call(
        client,
        "find_relationships",
        json!({"from_table":"gadgets","to_table":"widgets","max_depth":1}),
        false,
    )
    .await?;
    let path: Value = serde_json::from_str(&relationship)?;
    let pair = &path["path"][0]["columns"][0];
    ensure!(
        path["found"] == true
            && path["hop_count"] == 1
            && pair["from_column"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("widget_id"))
            && pair["to_column"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("id")),
        "expected gadgets.widget_id → widgets.id: {relationship}"
    );
    println!("find_relationships OK");
    let compact = query(
        client,
        json!({"sql":"SELECT name FROM widgets ORDER BY id", "format":"compact", "max_rows":1}),
    )
    .await?;
    ensure!(
        compact["rows"] == json!([["one"]]) && compact["truncated"] == true,
        "expected one compact row and truncation: {compact}"
    );
    let plan = call(
        client,
        "explain",
        json!({"sql":"SELECT id FROM widgets"}),
        false,
    )
    .await?;
    check_plan(&serde_json::from_str(&plan)?)?;
    println!("explain OK");

    // Scope both the insert and cleanup to this run. The container is also
    // removed by the script if the client, transport or verification fails.
    let id = i32::from_str_radix(&token[..7], 16)? + 1;
    let label = format!("created-{token}");
    let insert = format!(
        "INSERT INTO gadgets (id, widget_id, label) SELECT {id}, widget_id, '{label}' FROM gadgets WHERE label = '{token}'"
    );
    let predicate = format!("id = {id} AND label = '{label}'");
    let read = json!({"sql": format!("SELECT label FROM gadgets WHERE {predicate}")});
    let rejected = call(
        client,
        "query",
        json!({"sql":insert, "expected_rows_affected":0}),
        true,
    )
    .await?;
    ensure!(
        rejected.contains("expected 0") && query(client, read.clone()).await?["row_count"] == 0,
        "row-count guard did not roll back the insert: {rejected}"
    );
    let written = query(client, json!({"sql":insert, "expected_rows_affected":1})).await?;
    let found = query(client, read.clone()).await;
    let delete = format!("DELETE FROM gadgets WHERE {predicate}");
    let removed = query(client, json!({"sql":delete, "expected_rows_affected":1})).await?;
    ensure!(
        written["committed"] == true && written["rows_affected"] == 1 && has_label(&found?, &label),
        "insert/read failed"
    );
    ensure!(
        removed["committed"] == true
            && removed["rows_affected"] == 1
            && query(client, read).await?["row_count"] == 0,
        "cleanup failed"
    );
    println!("query: rollback, guarded insert, read and cleanup OK");

    // Never issue destructive denial probes against an existing table, even
    // if a regression were to bypass the permission gate.
    let absent = format!("absent_{id}");
    let missing = call(
        client,
        "query",
        json!({"sql": format!("SELECT * FROM {absent}")}),
        true,
    )
    .await?;
    ensure!(
        missing.to_ascii_lowercase().contains(&absent) || missing.contains("ORA-00942"),
        "unexpected database error: {missing}"
    );
    for (sql, reason) in [
        (
            format!("UPDATE {absent} SET id = 1 WHERE id = 2"),
            "not permitted",
        ),
        (format!("DELETE FROM {absent}"), "without a WHERE"),
        (format!("DROP TABLE {absent}"), "not permitted"),
        ("SELECT 1; SELECT 2".to_owned(), "one statement"),
    ] {
        let error = call(client, "query", json!({"sql":sql}), true).await?;
        ensure!(error.contains(reason), "wrong denial for {sql}: {error}");
    }
    println!("query: database error and gate denials OK");
    Ok(())
}

fn check_plan(result: &Value) -> Result<()> {
    let columns = result["columns"]
        .as_array()
        .context("missing explain columns")?;
    ensure!(
        columns.iter().any(|c| matches!(
            c.as_str(),
            Some("QUERY PLAN" | "StmtText" | "PLAN_TABLE_OUTPUT")
        )) && !columns
            .iter()
            .any(|c| c.as_str().is_some_and(|s| s.eq_ignore_ascii_case("id")))
            && result["row_count"].as_u64().is_some_and(|n| n > 0),
        "expected a nonempty plan, got {result}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_a_local_fixture_with_a_valid_token() {
        let token = "0123456789abcdef0123456789abcdef";
        let parse = |engine: &str, port: &str, token: &str| {
            Fixture::parse(&[engine.into(), port.into(), token.into()])
        };
        assert!(Fixture::parse(&[]).is_err());
        assert!(parse("postgres", "0", token).is_err());
        assert!(parse("postgres", "1234/db?host=example.org", token).is_err());
        assert!(parse("postgres", "1234", &token.replace('0', "'")).is_err());
        assert!(parse("postgres", "1234", "").is_err());
        assert!(parse("unknown", "1234", token).is_err());
        for driver in ["postgres", "oracle", "sqlserver"] {
            assert!(
                parse(driver, "1234", token)
                    .unwrap()
                    .dsn
                    .contains("@127.0.0.1:1234")
            );
        }
    }

    #[test]
    fn requires_exactly_one_matching_marker() {
        assert!(has_label(&json!({"rows":[{"LABEL":"a"}]}), "a"));
        assert!(has_label(&json!({"rows":[{"label":"a"}]}), "a"));
        for rows in [
            json!([]),
            json!([{"label":"ab"}]),
            json!([{"label":"a"},{"label":"a"}]),
        ] {
            assert!(!has_label(&json!({"rows":rows}), "a"));
        }
    }

    #[test]
    fn explain_must_return_a_plan_instead_of_the_query_rows() {
        for name in ["QUERY PLAN", "StmtText", "PLAN_TABLE_OUTPUT"] {
            assert!(check_plan(&json!({"columns":[name], "row_count":1})).is_ok());
        }
        for columns in [json!(["id"]), json!(["ID", "StmtText"]), json!([])] {
            assert!(check_plan(&json!({"columns":columns, "row_count":1})).is_err());
        }
        assert!(check_plan(&json!({"columns":["StmtText"], "row_count":0})).is_err());
    }
}
