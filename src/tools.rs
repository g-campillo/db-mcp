//! Tool contracts, preflight checks and execution for a single database.
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::audit::{AuditRecord, Auditor};
use crate::config::ResolvedConfig;
use crate::connection::Connection;
use crate::db::{DbAdapter, ExecutionOptions, QueryResult};
use crate::json::bounded_result;
use crate::permissions::{Op, StatementPlan, authorize, perms_to_string};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Query,
    Explain,
    ListSchemas,
    ListTables,
    Describe,
    Search,
    Relationships,
}

const TOOLS: [(Kind, &str, &str); 7] = [
    (
        Kind::Query,
        "query",
        "Execute one SQL statement. Each write commits independently. Use expected_rows_affected to guard writes. Never retry a write with an unknown outcome without checking the database.",
    ),
    (
        Kind::ListSchemas,
        "list_schemas",
        "List visible database schemas or owners.",
    ),
    (
        Kind::ListTables,
        "list_tables",
        "List tables and views, optionally filtered by schema. Row estimates may be stale.",
    ),
    (
        Kind::Describe,
        "describe_table",
        "Describe one table's columns, constraints, foreign keys in both directions and indexes. Specify schema to resolve ambiguity.",
    ),
    (
        Kind::Search,
        "search_schema",
        "Find tables or columns by case-insensitive substring. SQL LIKE wildcards % and _ are supported.",
    ),
    (
        Kind::Relationships,
        "find_relationships",
        "Find a shortest join path through declared foreign keys in the visible catalog, in either direction. Specify schema names for ambiguous tables.",
    ),
    (
        Kind::Explain,
        "explain",
        "Show the execution plan of one read-only statement without running it.",
    ),
];

fn input_schema(kind: Kind, max_rows: usize) -> JsonObject {
    let string = json!({"type":"string", "minLength":1});
    let (props, required) = match kind {
        Kind::Query => (
            json!({
                "sql":string,
                "expected_rows_affected":{"type":"integer","minimum":0,"description":"Roll back if the write affects a different number of rows."},
                "max_rows":{"type":"integer","minimum":1,"maximum":max_rows,"description":"Lower the result row limit for this call. Does not limit rows modified."},
                "format":{"type":"string","enum":["objects","compact"],"description":"Compact rows are arrays aligned with columns."}
            }),
            vec!["sql"],
        ),
        Kind::Explain => (json!({"sql":string}), vec!["sql"]),
        Kind::ListSchemas => (json!({}), vec![]),
        Kind::ListTables => (json!({"schema":string}), vec![]),
        Kind::Describe => (json!({"table":string, "schema":string}), vec!["table"]),
        Kind::Search => (
            json!({"pattern":string,"schema":string,"type":{"type":"string","enum":["table","column"]}}),
            vec!["pattern"],
        ),
        Kind::Relationships => (
            json!({
                "from_table":string,"to_table":string,"from_schema":string,"to_schema":string,
                "max_depth":{"type":"integer","minimum":1,"maximum":6,"default":3}
            }),
            vec!["from_table", "to_table"],
        ),
    };
    JsonObject::from_iter([
        ("type".into(), json!("object")),
        ("properties".into(), props),
        ("required".into(), json!(required)),
        ("additionalProperties".into(), json!(false)),
    ])
}

fn output_schema(kind: Kind) -> JsonObject {
    // The byte-limit fallback may contain only truncation and commit metadata.
    let result_set = json!({
        "type":"object",
        "properties":{
            "columns":{"type":"array","items":{"type":"string"}},
            "rows":{"type":"array","items":{"type":["object","array"]}},
            "row_count":{"type":"integer","minimum":0},
            "rows_affected":{"type":"integer","minimum":0},
            "committed":{"type":"boolean"},
            "truncated":{"type":"boolean"},
            "truncated_reason":{"type":"string"}
        }
    });
    let mut schema = match kind {
        Kind::Describe | Kind::Search => json!({
            "type":"object",
            "properties":{"truncated":{"type":"boolean"},"truncated_reason":{"type":"string"}},
            "additionalProperties":result_set
        }),
        Kind::Relationships => json!({
            "type":"object",
            "properties":{
                "found":{"type":"boolean"},
                "path":{"type":"array","items":{"type":"object"}},
                "hop_count":{"type":"integer"},
                "join_sql":{"type":"string"},
                "truncated":{"type":"boolean"},
                "truncated_reason":{"type":"string"}
            }
        }),
        _ => result_set,
    };
    std::mem::take(schema.as_object_mut().unwrap())
}

pub fn tool_definitions(cfg: &ResolvedConfig) -> Vec<Tool> {
    let target = [&cfg.label, &cfg.database, &cfg.oracle_sid]
        .into_iter()
        .find(|name| !name.is_empty())
        .map_or(String::new(), |n| format!(" {n}"));
    let summary = format!(
        "{}{} ({}). Limit: {} rows, {} bytes (0 = unlimited).",
        cfg.display_name,
        target,
        perms_to_string(&cfg.perms),
        cfg.max_rows,
        cfg.max_result_bytes
    );
    TOOLS
        .iter()
        .map(|&(kind, name, desc)| {
            let read_only = kind != Kind::Query || cfg.perms.iter().all(|op| *op == Op::Read);
            let mut description = format!("{desc} {summary}");
            if kind == Kind::Query
                && let Some(limit) = cfg.max_rows_affected
            {
                description.push_str(&format!(" At most {limit} rows may be modified."));
            }
            let mut tool = Tool::new(name, description, input_schema(kind, cfg.max_rows))
                .with_annotations(
                    ToolAnnotations::default()
                        .read_only(read_only)
                        .destructive(!read_only)
                        .idempotent(read_only)
                        .open_world(false),
                );
            tool.output_schema = Some(Arc::new(output_schema(kind)));
            tool
        })
        .collect()
}

/// Enforce the same small set of input types we advertise. In particular, a
/// misspelled write guard must never silently become an unguarded mutation.
fn validate(kind: Kind, args: &JsonObject, max_rows: usize) -> Result<()> {
    let schema = input_schema(kind, max_rows);
    for key in schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
    {
        ensure!(args.contains_key(key), "{key} is required");
    }
    for (key, value) in args {
        let spec = schema["properties"]
            .get(key)
            .with_context(|| format!("unknown argument: {key}"))?;
        if spec["type"] == "integer" {
            let n = value
                .as_u64()
                .with_context(|| format!("{key} must be a nonnegative integer"))?;
            let min = spec["minimum"].as_u64().unwrap_or(0);
            let max = spec["maximum"].as_u64().unwrap_or(u64::MAX);
            ensure!(
                (min..=max).contains(&n),
                "{key} must be between {min} and {max}"
            );
        } else {
            let s = value
                .as_str()
                .with_context(|| format!("{key} must be a string"))?;
            ensure!(!s.trim().is_empty(), "{key} is required");
            ensure!(!s.contains('\0'), "{key} contains a null character");
            if let Some(choices) = spec["enum"].as_array() {
                ensure!(
                    choices.contains(value),
                    "{key} must be one of {}",
                    spec["enum"]
                );
            }
        }
    }
    Ok(())
}

pub struct ToolState {
    conn: Arc<Connection>,
    auditor: Option<Arc<Auditor>>,
}

impl ToolState {
    pub fn new(conn: Arc<Connection>, auditor: Option<Arc<Auditor>>) -> Self {
        Self { conn, auditor }
    }

    pub fn conn(&self) -> &Arc<Connection> {
        &self.conn
    }

    fn log(&self, record: &AuditRecord<'_>) {
        if let Some(audit) = &self.auditor {
            audit.log(record);
        }
    }
}

fn preflight(
    cfg: &ResolvedConfig,
    kind: Kind,
    sql: &str,
    expected: Option<u64>,
) -> Result<Option<StatementPlan>> {
    if kind != Kind::Query && !cfg.perms.contains(&Op::Read) {
        bail!("read is not permitted on connection \"{}\"", cfg.name);
    }
    if !matches!(kind, Kind::Query | Kind::Explain) {
        return Ok(None);
    }
    ensure!(!sql.is_empty(), "sql is required");
    let plan = authorize(sql, cfg.sql_driver, &cfg.perms, cfg.allow_unfiltered_writes)?;
    ensure!(
        kind != Kind::Explain || !plan.writes,
        "explain only supports read statements"
    );
    ensure!(
        expected.is_none() || plan.writes,
        "expected_rows_affected requires a write"
    );
    if let (Some(expected), Some(max)) = (expected, cfg.max_rows_affected) {
        ensure!(
            expected <= max,
            "expected_rows_affected exceeds DB_MAX_ROWS_AFFECTED ({max})"
        );
    }
    if plan.has_secondary_write && (expected.is_some() || cfg.max_rows_affected.is_some()) {
        bail!("cannot verify rows affected by a data-modifying CTE or secondary write");
    }
    Ok(Some(plan))
}

/// The request token and deadline apply to waits (including the pool), as
/// well as driver I/O. Cancellation of an already dispatched write cannot
/// prove rollback. Signal blocking workers before dropping the future.
async fn bounded<T>(
    cancel: &CancellationToken,
    timeout: Duration,
    stage: &str,
    writes: bool,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    if timeout.is_zero() {
        cancel.cancel();
        bail!("{stage} timed out before execution");
    }
    let reason = tokio::select! {
        biased;
        _ = cancel.cancelled() => "cancelled",
        _ = tokio::time::sleep(timeout) => "timed out",
        result = work => return result,
    };
    cancel.cancel();
    if writes {
        bail!("{stage} {reason}; write outcome unknown, verify before retrying");
    }
    bail!("{stage} {reason}");
}

pub async fn call(
    state: &ToolState,
    name: &str,
    args: Option<&JsonObject>,
    request: CancellationToken,
) -> Option<Result<Value>> {
    let &(kind, _, _) = TOOLS.iter().find(|(_, n, _)| *n == name)?;
    let empty = JsonObject::new();
    let args = args.unwrap_or(&empty);
    let cfg = state.conn.cfg();
    if let Err(e) = validate(kind, args, cfg.max_rows) {
        return Some(Err(e));
    }
    let text = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    let sql = if kind == Kind::Explain {
        text("sql")
            .trim()
            .trim_end_matches([';', ' ', '\r', '\t', '\n'])
    } else {
        text("sql")
    };
    let expected = args.get("expected_rows_affected").and_then(Value::as_u64);
    let id = uuid::Uuid::new_v4().to_string();
    let mut record = AuditRecord {
        request_id: &id,
        driver: cfg.display_name,
        connection: &cfg.name,
        event: "denied",
        tool: name,
        op: "read",
        sql: (!sql.is_empty()).then_some(sql),
        rows: None,
        rows_affected: None,
        truncated: None,
        duration_ms: 0,
        error: None,
    };
    let plan = match preflight(cfg, kind, sql, expected) {
        Ok(plan) => plan,
        Err(err) => {
            let reason = err.to_string();
            record.error = Some(&reason);
            record.op = "denied";
            state.log(&record);
            return Some(Err(err));
        }
    };
    let cancel = request.child_token();
    let _on_drop = cancel.clone().drop_guard();
    let start = Instant::now();
    let open = bounded(&cancel, cfg.timeout, "connection", false, state.conn.get()).await;
    let db = match open {
        Ok(db) => db,
        Err(e) => {
            if plan.is_some() {
                let reason = e.to_string();
                record.event = "error";
                record.op = "connect";
                record.error = Some(&reason);
                record.duration_ms = start.elapsed().as_millis() as u64;
                state.log(&record);
            }
            return Some(Err(anyhow::anyhow!(
                "connection \"{}\" unavailable: {e}",
                cfg.name
            )));
        }
    };
    if let Some(plan) = plan {
        let ops = plan
            .ops
            .iter()
            .copied()
            .map(Op::as_str)
            .collect::<Vec<_>>()
            .join(",");
        record.op = &ops;
        if plan.writes {
            record.event = "started";
            state.log(&record);
        }
        let compact = match text("format") {
            "compact" => true,
            "objects" => false,
            _ => cfg.compact,
        };
        let options = ExecutionOptions {
            compact,
            expected_rows_affected: expected,
            max_rows_affected: cfg.max_rows_affected.filter(|_| plan.writes),
            max_rows: args
                .get("max_rows")
                .and_then(Value::as_u64)
                .map_or(cfg.max_rows, |n| n as usize),
            cancel: cancel.clone(),
        };
        let work = if kind == Kind::Explain {
            db.explain(sql)
        } else {
            db.execute(sql, &plan, &options)
        };
        let run = bounded(
            &cancel,
            cfg.timeout.saturating_sub(start.elapsed()),
            "query",
            plan.writes,
            work,
        )
        .await;
        let result = match run {
            Ok(rows) => {
                record.rows_affected = rows.rows_affected;
                record.event = if plan.writes { "committed" } else { "success" };
                let rendered = render_query(rows, compact, cfg.max_result_bytes, plan.writes);
                if let Ok(ref body) = rendered {
                    record.rows = body["row_count"].as_u64();
                    record.truncated = body["truncated"].as_bool();
                }
                rendered
            }
            Err(err) => {
                state.conn.invalidate_on_auth_error(&db, &err.to_string());
                record.event = if plan.writes && err.to_string().contains("outcome unknown") {
                    "unknown"
                } else {
                    "error"
                };
                Err(err)
            }
        };
        let error = result.as_ref().err().map(ToString::to_string);
        record.error = error.as_deref();
        record.duration_ms = start.elapsed().as_millis() as u64;
        state.log(&record);
        Some(result)
    } else {
        let work = catalog(&*db, kind, args);
        let result = bounded(
            &cancel,
            cfg.timeout.saturating_sub(start.elapsed()),
            "catalog query",
            false,
            work,
        )
        .await;
        if let Err(ref err) = result {
            state.conn.invalidate_on_auth_error(&db, &err.to_string());
        }
        Some(result.and_then(|value| bounded_result(value, cfg.compact, cfg.max_result_bytes)))
    }
}

fn render_query(rows: QueryResult, compact: bool, max_bytes: usize, writes: bool) -> Result<Value> {
    let mut value = serde_json::to_value(rows)?;
    if writes {
        value["committed"] = json!(true);
    }
    let output = bounded_result(value, compact, max_bytes);
    if writes {
        output.context("write committed; could not render result, do not retry")
    } else {
        output
    }
}

async fn catalog(db: &dyn DbAdapter, kind: Kind, args: &JsonObject) -> Result<Value> {
    let text = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    let schema = text("schema");
    Ok(match kind {
        Kind::ListSchemas => serde_json::to_value(db.list_schemas().await?)?,
        Kind::ListTables => serde_json::to_value(db.list_tables(schema).await?)?,
        Kind::Describe => {
            let table = text("table");
            let sections = db.describe_table(table, schema).await?;
            if sections
                .0
                .iter()
                .any(|(key, r)| key == "columns" && r.row_count == 0 && r.truncated != Some(true))
            {
                let owner = if schema.is_empty() {
                    String::new()
                } else {
                    format!(" in schema \"{schema}\"")
                };
                bail!("table \"{table}\" not found{owner}; try search_schema");
            }
            serde_json::to_value(sections)?
        }
        Kind::Search => serde_json::to_value(
            db.search_schema(text("pattern"), text("type"), schema)
                .await?,
        )?,
        Kind::Relationships => crate::relationships::find(
            db.relationships().await?,
            text("from_table"),
            text("to_table"),
            text("from_schema"),
            text("to_schema"),
            args.get("max_depth").and_then(Value::as_u64).unwrap_or(3) as usize,
        )?,
        Kind::Query | Kind::Explain => unreachable!("SQL tools have a statement plan"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use crate::db::{SectionResult, rows::affected_result};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn config(perms: &str) -> ResolvedConfig {
        load_config(|key| {
            Some(
                match key {
                    "DB_DRIVER" => "postgres",
                    "DB_DSN" => "postgres://secret@localhost/db",
                    "DB_PERMISSIONS" => perms,
                    "DB_LABEL" => "test database",
                    "DB_MAX_ROWS_AFFECTED" => "4",
                    _ => return None,
                }
                .to_owned(),
            )
        })
        .unwrap()
    }

    struct Mock {
        cfg: ResolvedConfig,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl DbAdapter for Mock {
        fn cfg(&self) -> &ResolvedConfig {
            &self.cfg
        }
        async fn execute(
            &self,
            sql: &str,
            plan: &StatementPlan,
            opts: &ExecutionOptions,
        ) -> Result<QueryResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(opts.max_rows_affected, plan.writes.then_some(4));
            if sql.contains("wait_for_cancel") {
                return std::future::pending().await;
            }
            if sql.contains("fail_login") {
                bail!("password authentication failed for user \"mock\"");
            }
            if plan.writes {
                opts.check_affected(Some(1))?;
            }
            let mut result = affected_result(plan.writes.then_some(1));
            if plan.returns_rows {
                result.columns = Some(vec!["n".into()]);
                result.rows = vec![json!({"n":1}), json!({"n":2})];
                result.rows.truncate(opts.max_rows);
                result.row_count = result.rows.len();
                result.truncated = (result.row_count < 2).then_some(true);
            }
            Ok(result)
        }
        async fn explain(&self, sql: &str) -> Result<QueryResult> {
            assert_eq!(sql, "SELECT 1");
            Ok(affected_result(None))
        }
        async fn list_schemas(&self) -> Result<QueryResult> {
            Ok(affected_result(None))
        }
        async fn list_tables(&self, _: &str) -> Result<QueryResult> {
            std::future::pending().await
        }
        async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
            assert_eq!((table, schema), ("missing", "sales"));
            Ok(SectionResult(vec![(
                "columns".into(),
                affected_result(None),
            )]))
        }
        async fn search_schema(&self, p: &str, k: &str, s: &str) -> Result<SectionResult> {
            assert_eq!((p, k, s), ("sku", "column", "sales"));
            Ok(SectionResult::default())
        }
        async fn relationships(&self) -> Result<QueryResult> {
            Ok(affected_result(None))
        }
        async fn probe(&self) -> Result<String> {
            unreachable!()
        }
        async fn close(&self) {}
    }

    fn setup(cfg: ResolvedConfig, audit: Option<Auditor>) -> (ToolState, Arc<Mock>) {
        let mock = Arc::new(Mock {
            cfg: cfg.clone(),
            calls: AtomicUsize::new(0),
        });
        let db = mock.clone();
        let conn = Connection::with_opener(
            cfg,
            Arc::new(move |_, _| {
                let db: Arc<dyn DbAdapter> = db.clone();
                Box::pin(async move { Ok(db) })
            }),
        );
        (ToolState::new(Arc::new(conn), audit.map(Arc::new)), mock)
    }
    async fn run(s: &ToolState, name: &str, args: Value) -> Result<Value> {
        call(s, name, args.as_object(), CancellationToken::new())
            .await
            .unwrap()
    }

    #[test]
    fn hints_reflect_permissions_and_keep_credentials_private() {
        for (perms, readonly) in [("read", true), ("create", false), ("read,delete", false)] {
            let list = serde_json::to_value(tool_definitions(&config(perms))).unwrap();
            assert!(!list.to_string().contains("secret"));
            assert!(
                list[0]["description"]
                    .as_str()
                    .unwrap()
                    .contains("test database")
            );
            assert_eq!(list[0]["annotations"]["readOnlyHint"], readonly);
            assert_eq!(list[0]["annotations"]["destructiveHint"], !readonly);
        }
    }

    #[tokio::test]
    async fn validate_every_tool_before_resolving_credentials() {
        let cfg = config("create");
        let conn = Connection::with_opener(cfg, Arc::new(|_, _| panic!("opened")));
        let s = ToolState::new(Arc::new(conn), None);
        for (name, args) in [
            ("list_tables", json!({})),
            ("list_schemas", json!({})),
            ("explain", json!({"sql":"SELECT 1"})),
            ("search_schema", json!({"pattern":"sku"})),
            ("describe_table", json!({"table":"x"})),
            (
                "find_relationships",
                json!({"from_table":"x","to_table":"y"}),
            ),
            ("query", json!({"sql":"SELECT 1"})),
            (
                "query",
                json!({"sql":"INSERT INTO t VALUES (2)","expected_rows_affected":5}),
            ),
            (
                "query",
                json!({"sql":"INSERT INTO t VALUES (2)","expected_rows_affected":null}),
            ),
            (
                "query",
                json!({"sql":"INSERT INTO t VALUES (2)","expected_rows_affected":1.5}),
            ),
        ] {
            assert!(run(&s, name, args).await.is_err(), "{name}");
        }
        let (s, m) = setup(config("read,update"), None);
        for (name, args) in [
            (
                "query",
                json!({"sql":"WITH x AS (UPDATE t SET n=1 WHERE id=1 RETURNING n) SELECT n FROM x"}),
            ),
            (
                "explain",
                json!({"sql":"UPDATE t SET n=1 WHERE id=1 RETURNING n"}),
            ),
            ("search_schema", json!({"pattern":"t","type":"typo"})),
            (
                "find_relationships",
                json!({"from_table":"x","to_table":"y","max_depth":7}),
            ),
        ] {
            assert!(run(&s, name, args).await.is_err(), "{name}");
        }
        assert_eq!(m.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn read_and_catalog_arguments_reach_the_right_method() {
        let (s, _) = setup(config("read"), None);
        for sql in ["SELECT(1)", "TABLE widgets", "VALUES (1)"] {
            let rows = run(
                &s,
                "query",
                json!({"sql":sql,"format":"compact","max_rows":1}),
            )
            .await
            .unwrap();
            assert_eq!(rows["rows"], json!([[1]]));
            assert_eq!(rows["truncated"], true);
            assert!(rows.get("committed").is_none());
        }
        run(&s, "explain", json!({"sql":" SELECT 1; "}))
            .await
            .unwrap();
        run(
            &s,
            "search_schema",
            json!({"pattern":"sku","type":"column","schema":"sales"}),
        )
        .await
        .unwrap();
        let err = run(
            &s,
            "describe_table",
            json!({"table":"missing","schema":"sales"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
        let path = run(
            &s,
            "find_relationships",
            json!({"from_table":"x","to_table":"y"}),
        )
        .await
        .unwrap();
        assert_eq!(path["found"], false);
        assert_eq!(path["max_depth"], 3);
    }

    #[tokio::test]
    async fn write_events_correlate_without_exposing_sql_or_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events");
        let audit =
            Auditor::open(|k| (k == "DB_AUDIT_PATH").then(|| path.display().to_string())).unwrap();
        let (s, m) = setup(config("read,update"), audit);
        let sql = "UPDATE widgets SET name='private' WHERE id=3 RETURNING id";
        let body = run(
            &s,
            "query",
            json!({"sql":sql,"expected_rows_affected":1,"max_rows":1}),
        )
        .await
        .unwrap();
        assert_eq!(body["committed"], true);
        assert_eq!(body["rows_affected"], 1);
        assert_eq!(body["rows"], json!([{"n":1}]));
        assert!(
            run(&s, "query", json!({"sql":sql,"expected_rows_affected":0}))
                .await
                .is_err()
        );
        assert!(
            run(&s, "query", json!({"sql":"DELETE FROM t WHERE id=1"}))
                .await
                .is_err()
        );
        let log = std::fs::read_to_string(path).unwrap();
        let records: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            records
                .iter()
                .map(|r| r["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["started", "committed", "started", "error", "denied"]
        );
        assert_eq!(records[1]["truncated"], true);
        assert_eq!(records[1]["connection"], "test database");
        assert_eq!(records[1]["request_id"], records[0]["request_id"]);
        assert_ne!(records[1]["request_id"], records[2]["request_id"]);
        assert_eq!(records[3]["request_id"], records[2]["request_id"]);
        assert!(
            records
                .iter()
                .all(|r| r.get("sql").is_none() && r.get("error").is_none())
        );
        assert_eq!(m.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancellation_and_deadlines_cover_open_catalog_and_mutations() {
        let mut cfg = config("read,create");
        cfg.timeout = Duration::from_millis(50);
        let conn = Connection::with_opener(
            cfg.clone(),
            Arc::new(|_, _| Box::pin(std::future::pending())),
        );
        let s = ToolState::new(Arc::new(conn), None);
        let err = run(&s, "list_schemas", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("connection timed out"));
        let (s, m) = setup(cfg, None);
        let err = run(&s, "list_tables", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("catalog query timed out"));
        let args = json!({"sql":"INSERT INTO wait_for_cancel VALUES (1)"});
        let err = run(&s, "query", args.clone()).await.unwrap_err();
        assert!(err.to_string().contains("write outcome unknown"));
        let token = CancellationToken::new();
        let (result, ()) = tokio::join!(biased;
            call(&s,"query",args.as_object(),token.clone()),
            async {token.cancel()}
        );
        assert!(
            result
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert_eq!(m.calls.load(Ordering::SeqCst), 2);
    }
}
