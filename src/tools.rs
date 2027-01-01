//! The five MCP tools for the one connection this process serves, the port
//! of the TypeScript build's src/tools.ts. There is no connection parameter
//! and no way to reach any other database: the project's .mcp.json defines
//! exactly this one.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use rmcp::model::{JsonObject, Tool};
use serde::Serialize;
use serde_json::{Value, json};

use crate::audit::{AuditRecord, Auditor};
use crate::config::ResolvedConfig;
use crate::connection::Connection;
use crate::db::{DbAdapter, QueryResult, SectionResult};
use crate::errors::error_message;
use crate::js::js_trim;
use crate::json::stringify_pretty;
use crate::permissions::{Op, authorize, perms_to_string, returns_rows};

/// Which tool a [`ToolSpec`] describes.
#[derive(Clone, Copy)]
enum Kind {
    Query,
    ListTables,
    DescribeTable,
    SearchSchema,
    Explain,
}

/// A tool argument. Every argument is a string.
struct Param {
    name: &'static str,
    description: &'static str,
    required: bool,
}

const fn required(name: &'static str, description: &'static str) -> Param {
    Param {
        name,
        description,
        required: true,
    }
}

const fn optional(name: &'static str, description: &'static str) -> Param {
    Param {
        name,
        description,
        required: false,
    }
}

/// A tool as registered: its name, its description before the connection
/// summary, and its arguments in schema order.
struct ToolSpec {
    kind: Kind,
    name: &'static str,
    description: &'static str,
    params: &'static [Param],
}

/// The tools in the order they were registered, which is the order of
/// `tools/list`.
const TOOLS: [ToolSpec; 5] = [
    ToolSpec {
        kind: Kind::Query,
        name: "query",
        description: "Execute a single SQL statement against the configured database. \
                      Exactly one statement per call; DDL (CREATE/ALTER/DROP/TRUNCATE), MERGE and stored procedures are denied.",
        params: &[required("sql", "the single SQL statement to execute")],
    },
    ToolSpec {
        kind: Kind::ListTables,
        name: "list_tables",
        description: "List base tables and views, optionally filtered by schema/owner. Requires read permission.",
        params: &[optional("schema", "optional schema or owner to filter by")],
    },
    ToolSpec {
        kind: Kind::DescribeTable,
        name: "describe_table",
        description: "Describe a table: columns, primary/unique constraints, foreign keys (both directions) and indexes. Requires read permission.",
        params: &[
            required("table", "the table name to describe"),
            optional("schema", "optional schema or owner of the table"),
        ],
    },
    ToolSpec {
        kind: Kind::SearchSchema,
        name: "search_schema",
        description: "Find tables and columns by case-insensitive name substring (SQL LIKE wildcards % and _ pass through). Requires read permission.",
        params: &[
            required(
                "pattern",
                "case-insensitive name substring to find; SQL LIKE wildcards (% and _) also work",
            ),
            optional(
                "type",
                "restrict the search to 'table' or 'column'; omit to search both",
            ),
            optional("schema", "optional schema or owner to filter by"),
        ],
    },
    ToolSpec {
        kind: Kind::Explain,
        name: "explain",
        description: "Show the execution plan for a read-only SQL statement without executing it (EXPLAIN / EXPLAIN PLAN / SHOWPLAN_ALL). Requires read permission.",
        params: &[required(
            "sql",
            "the read-only SQL statement to plan (it is not executed)",
        )],
    },
];

/// Names the one database this server serves and its permitted operations,
/// appended to each tool description.
pub fn conn_description(cfg: &ResolvedConfig) -> String {
    let target = if cfg.database.is_empty() {
        &cfg.oracle_sid
    } else {
        &cfg.database
    };
    let target = if target.is_empty() {
        String::new()
    } else {
        format!(" {target}")
    };
    format!(
        "Connection: {}{target} ({}).",
        cfg.display_name,
        perms_to_string(&cfg.perms)
    )
}

/// The five tools as `tools/list` reports them, schemas key for key as the
/// TypeScript SDK generated them from zod.
pub fn tool_definitions(cfg: &ResolvedConfig) -> Vec<Tool> {
    let summary = conn_description(cfg);
    TOOLS
        .iter()
        .map(|spec| {
            Tool::new(
                spec.name,
                format!("{} {summary}", spec.description),
                input_schema(spec),
            )
        })
        .collect()
}

fn input_schema(spec: &ToolSpec) -> JsonObject {
    let mut properties = JsonObject::new();
    for param in spec.params {
        // zod's describe() put the description after the type of a required
        // string and before it once optional() wrapped it.
        let property = if param.required {
            json!({"type": "string", "description": param.description})
        } else {
            json!({"description": param.description, "type": "string"})
        };
        properties.insert(param.name.to_owned(), property);
    }
    let required: Vec<&str> = spec
        .params
        .iter()
        .filter(|param| param.required)
        .map(|param| param.name)
        .collect();

    let mut schema = JsonObject::new();
    schema.insert("type".to_owned(), json!("object"));
    schema.insert(
        "$schema".to_owned(),
        json!("https://json-schema.org/draft/2020-12/schema"),
    );
    schema.insert("properties".to_owned(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_owned(), json!(required));
    }
    schema
}

/// What the tools share: the connection and the audit log.
pub struct ToolState {
    conn: Arc<Connection>,
    auditor: Option<Arc<Auditor>>,
}

/// A tool's answer: Ok with the text of a success, Err with the text of an
/// error result.
type Outcome = std::result::Result<String, String>;

impl ToolState {
    pub fn new(conn: Arc<Connection>, auditor: Option<Arc<Auditor>>) -> Self {
        ToolState { conn, auditor }
    }

    pub fn conn(&self) -> &Arc<Connection> {
        &self.conn
    }

    /// The adapter, or the error result for a connection that won't open.
    async fn adapter(&self) -> std::result::Result<Arc<dyn DbAdapter>, String> {
        self.conn.get().await.map_err(|e| {
            format!(
                "connection \"{}\" unavailable: {}",
                self.conn.cfg().name,
                error_message(&e)
            )
        })
    }

    /// Awaits `run`, logs one audit record for the statement, and answers
    /// with its result.
    async fn run_audited(
        &self,
        db: &dyn DbAdapter,
        tool: &str,
        sql: &str,
        ops: &[Op],
        run: impl Future<Output = Result<QueryResult>>,
    ) -> Outcome {
        let start = Instant::now();
        let res = run.await.map_err(|e| error_message(&e));
        if let Some(auditor) = &self.auditor {
            let op: Vec<&str> = ops.iter().map(|op| op.as_str()).collect();
            auditor.log(&AuditRecord {
                connection: &db.cfg().name,
                tool,
                op: &op.join(","),
                sql,
                rows: res.as_ref().ok().map(|r| r.row_count as u64),
                rows_affected: res.as_ref().ok().and_then(|r| r.rows_affected),
                duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                error: res.as_ref().err().map(String::as_str),
            });
        }
        match res {
            Ok(result) => json_text(&result),
            Err(error) => Err(format!("query failed: {error}")),
        }
    }
}

/// Runs the tool `name` with `args`: `None` for a tool that does not exist,
/// otherwise the result's text and whether it is an error. Absent arguments
/// count as an empty object.
pub async fn call(
    state: &ToolState,
    name: &str,
    args: Option<&JsonObject>,
) -> Option<(String, bool)> {
    let spec = TOOLS.iter().find(|spec| spec.name == name)?;
    let no_args = JsonObject::new();
    let args = args.unwrap_or(&no_args);
    let outcome = match validate(spec, args) {
        Some(message) => Err(message),
        None => {
            let text = |key: &str| args.get(key).and_then(Value::as_str);
            let schema = text("schema").unwrap_or_default();
            match spec.kind {
                Kind::Query => query(state, text("sql").unwrap_or_default()).await,
                Kind::ListTables => list_tables(state, schema).await,
                Kind::DescribeTable => {
                    describe_table(state, text("table").unwrap_or_default(), schema).await
                }
                Kind::SearchSchema => {
                    let pattern = text("pattern").unwrap_or_default();
                    search_schema(state, pattern, text("type").unwrap_or_default(), schema).await
                }
                Kind::Explain => explain(state, text("sql").unwrap_or_default()).await,
            }
        }
    };
    Some(match outcome {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    })
}

/// The error zod 4 reported through the TypeScript SDK when an argument is
/// missing or not a string, every issue in schema order. Unknown keys are
/// ignored.
fn validate(spec: &ToolSpec, args: &JsonObject) -> Option<String> {
    let issues: Vec<String> = spec
        .params
        .iter()
        .filter_map(|param| {
            let received = match args.get(param.name) {
                Some(Value::String(_)) => return None,
                None if !param.required => return None,
                None => "undefined",
                Some(Value::Null) => "null",
                Some(Value::Bool(_)) => "boolean",
                Some(Value::Number(_)) => "number",
                Some(Value::Array(_)) => "array",
                Some(Value::Object(_)) => "object",
            };
            Some(format!(
                "{}: Invalid input: expected string, received {received}",
                param.name
            ))
        })
        .collect();
    (!issues.is_empty()).then(|| {
        format!(
            "Input validation error: Invalid arguments for tool {}: {}",
            spec.name,
            issues.join(", ")
        )
    })
}

/// The operations `sql` performs, or the error result when the connection
/// does not permit them.
fn authorize_on(db: &dyn DbAdapter, sql: &str) -> std::result::Result<Vec<Op>, String> {
    let cfg = db.cfg();
    authorize(sql, cfg.sql_driver, &cfg.perms, cfg.allow_unfiltered_writes)
        .map_err(|e| error_message(&e))
}

/// An error result unless the connection permits reads.
fn read_gate(db: &dyn DbAdapter) -> std::result::Result<(), String> {
    if db.cfg().perms.contains(&Op::Read) {
        Ok(())
    } else {
        Err(format!(
            "read is not permitted on connection \"{}\"",
            db.cfg().name
        ))
    }
}

/// Answers with a catalog call's result, or its error as a query failure.
/// Catalog calls run fixed SQL and are not audited.
async fn catalog<T: Serialize>(run: impl Future<Output = Result<T>>) -> Outcome {
    match run.await {
        Ok(result) => json_text(&result),
        Err(e) => Err(format!("query failed: {}", error_message(&e))),
    }
}

/// `JSON.stringify(value, null, 2)`.
fn json_text(value: &impl Serialize) -> Outcome {
    serde_json::to_value(value)
        .map(|value| stringify_pretty(&value))
        .map_err(|e| format!("query failed: {e}"))
}

async fn query(state: &ToolState, sql: &str) -> Outcome {
    if js_trim(sql).is_empty() {
        return Err("sql is required".to_owned());
    }
    let db = state.adapter().await?;
    let ops = authorize_on(&*db, sql)?;
    let run = if returns_rows(sql, db.cfg().sql_driver) {
        db.run_read(sql)
    } else {
        db.run_write(sql)
    };
    state.run_audited(&*db, "query", sql, &ops, run).await
}

async fn list_tables(state: &ToolState, schema: &str) -> Outcome {
    let db = state.adapter().await?;
    read_gate(&*db)?;
    catalog(db.list_tables(schema)).await
}

async fn describe_table(state: &ToolState, table: &str, schema: &str) -> Outcome {
    if js_trim(table).is_empty() {
        return Err("table is required".to_owned());
    }
    let db = state.adapter().await?;
    read_gate(&*db)?;
    let sections = db.describe_table(table, schema).await;
    if sections.as_ref().is_ok_and(no_such_table) {
        return Err(table_not_found(table, schema));
    }
    catalog(std::future::ready(sections)).await
}

/// Whether a describe_table answer found no table: its "columns" section
/// has no rows. Every adapter answers a table it cannot see with empty
/// sections, which told the agent nothing.
fn no_such_table(sections: &SectionResult) -> bool {
    sections
        .0
        .iter()
        .any(|(name, result)| name == "columns" && result.row_count == 0)
}

/// The error for a table describe_table cannot find. It names the schema
/// when one was given and points to search_schema to find the right name.
fn table_not_found(table: &str, schema: &str) -> String {
    if js_trim(schema).is_empty() {
        format!("table \"{table}\" not found; try search_schema")
    } else {
        format!("table \"{table}\" not found in schema \"{schema}\"; try search_schema")
    }
}

async fn search_schema(state: &ToolState, pattern: &str, kind: &str, schema: &str) -> Outcome {
    if js_trim(pattern).is_empty() {
        return Err("pattern is required".to_owned());
    }
    if !matches!(kind, "" | "table" | "column") {
        return Err("type must be \"table\" or \"column\" (or omitted for both)".to_owned());
    }
    let db = state.adapter().await?;
    read_gate(&*db)?;
    catalog(db.search_schema(pattern, kind, schema)).await
}

async fn explain(state: &ToolState, sql: &str) -> Outcome {
    // Oracle rejects a trailing semicolon inside EXPLAIN PLAN FOR; trimming
    // is harmless on the other engines.
    let sql_text = js_trim(sql).trim_end_matches([';', ' ', '\t', '\r', '\n']);
    if sql_text.is_empty() {
        return Err("sql is required".to_owned());
    }
    let db = state.adapter().await?;
    read_gate(&*db)?;
    let ops = authorize_on(&*db, sql_text)?;
    if ops != [Op::Read] {
        return Err("explain only supports read statements".to_owned());
    }
    state
        .run_audited(&*db, "explain", sql_text, &ops, db.explain(sql_text))
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use anyhow::{anyhow, bail};
    use serde_json::{Value, json};

    use super::*;
    use crate::config::load_config;
    use crate::connection::Opener;
    use crate::db::rows::affected_result;

    /// The config for exactly these variables, so the ambient environment
    /// can't leak in.
    fn cfg(vars: &[(&str, &str)]) -> ResolvedConfig {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        load_config(|k| map.get(k).cloned()).unwrap()
    }

    fn pg_cfg(perms: &str) -> ResolvedConfig {
        cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://h/d"),
            ("DB_PERMISSIONS", perms),
        ])
    }

    fn result(column: &str, value: Value) -> QueryResult {
        QueryResult {
            columns: Some(vec![column.to_owned()]),
            rows: vec![json!({ column: value })],
            row_count: 1,
            truncated: None,
            truncated_reason: None,
            rows_affected: None,
        }
    }

    /// An adapter that records each call and answers with canned results,
    /// or with `error` for every call when it is set.
    struct FakeAdapter {
        cfg: ResolvedConfig,
        error: Option<&'static str>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeAdapter {
        fn answer<T>(&self, call: String, ok: T) -> Result<T> {
            self.calls.lock().unwrap().push(call);
            match self.error {
                Some(message) => Err(anyhow!(message)),
                None => Ok(ok),
            }
        }
    }

    #[async_trait::async_trait]
    impl DbAdapter for FakeAdapter {
        fn cfg(&self) -> &ResolvedConfig {
            &self.cfg
        }
        async fn run_read(&self, sql: &str) -> Result<QueryResult> {
            self.answer(format!("run_read {sql}"), result("n", json!(1)))
        }
        async fn run_write(&self, sql: &str) -> Result<QueryResult> {
            self.answer(format!("run_write {sql}"), affected_result(Some(3)))
        }
        async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
            self.answer(
                format!("list_tables {schema:?}"),
                result("table_name", json!("widgets")),
            )
        }
        async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
            // "missing" stands for a table the database does not have: the
            // adapters answer it with empty sections.
            let columns = match table {
                "missing" => QueryResult {
                    rows: Vec::new(),
                    row_count: 0,
                    ..result("column_name", json!("id"))
                },
                _ => result("column_name", json!("id")),
            };
            self.answer(
                format!("describe_table {table:?} {schema:?}"),
                SectionResult(vec![("columns".to_owned(), columns)]),
            )
        }
        async fn search_schema(
            &self,
            pattern: &str,
            kind: &str,
            schema: &str,
        ) -> Result<SectionResult> {
            self.answer(
                format!("search_schema {pattern:?} {kind:?} {schema:?}"),
                SectionResult(vec![("tables".to_owned(), affected_result(None))]),
            )
        }
        async fn explain(&self, sql: &str) -> Result<QueryResult> {
            self.answer(
                format!("explain {sql}"),
                result("QUERY PLAN", json!("Result")),
            )
        }
        async fn probe(&self) -> Result<String> {
            bail!("unused")
        }
        async fn close(&self) {}
    }

    /// Tool state over a FakeAdapter, auditing to a file in a temporary
    /// directory.
    struct Harness {
        state: ToolState,
        adapter: Arc<FakeAdapter>,
        audit_path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Harness {
        fn new(perms: &str) -> Self {
            Self::build(pg_cfg(perms), None)
        }

        fn failing(perms: &str, error: &'static str) -> Self {
            Self::build(pg_cfg(perms), Some(error))
        }

        fn build(cfg: ResolvedConfig, error: Option<&'static str>) -> Self {
            let adapter = Arc::new(FakeAdapter {
                cfg: cfg.clone(),
                error,
                calls: Mutex::default(),
            });
            let opened = adapter.clone();
            let opener: Opener = Arc::new(move |_, _| {
                let adapter: Arc<dyn DbAdapter> = opened.clone();
                Box::pin(async move { Ok(adapter) })
            });
            let dir = tempfile::tempdir().unwrap();
            let audit_path = dir.path().join("audit.jsonl");
            let audit_text = audit_path.to_str().unwrap().to_owned();
            let auditor = Auditor::open(|k| (k == "DB_AUDIT_PATH").then(|| audit_text.clone()))
                .unwrap()
                .unwrap();
            Harness {
                state: ToolState::new(
                    Arc::new(Connection::with_opener(cfg, opener)),
                    Some(Arc::new(auditor)),
                ),
                adapter,
                audit_path,
                _dir: dir,
            }
        }

        async fn call(&self, name: &str, args: Value) -> (String, bool) {
            call(&self.state, name, args.as_object())
                .await
                .unwrap_or_else(|| panic!("no tool {name}"))
        }

        fn calls(&self) -> Vec<String> {
            self.adapter.calls.lock().unwrap().clone()
        }

        fn audit(&self) -> Vec<Value> {
            std::fs::read_to_string(&self.audit_path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    /// Tool state whose connection never opens.
    fn unavailable() -> ToolState {
        let opener: Opener =
            Arc::new(|_, _| Box::pin(async { Err(anyhow!("connect ECONNREFUSED 127.0.0.1:1")) }));
        ToolState::new(
            Arc::new(Connection::with_opener(
                pg_cfg("read,create,update,delete"),
                opener,
            )),
            None,
        )
    }

    fn error(text: &str) -> (String, bool) {
        (text.to_owned(), true)
    }

    // Every message below is what the TypeScript server answered.

    #[tokio::test]
    async fn arguments_are_validated_as_zod_did() {
        let h = Harness::new("read");
        let prefix = "Input validation error: Invalid arguments for tool";
        let cases = [
            (
                "query",
                json!({}),
                "query: sql: Invalid input: expected string, received undefined",
            ),
            (
                "query",
                json!({"sql": 1}),
                "query: sql: Invalid input: expected string, received number",
            ),
            (
                "query",
                json!({"sql": true}),
                "query: sql: Invalid input: expected string, received boolean",
            ),
            (
                "query",
                json!({"sql": []}),
                "query: sql: Invalid input: expected string, received array",
            ),
            (
                "query",
                json!({"sql": {}}),
                "query: sql: Invalid input: expected string, received object",
            ),
            (
                "query",
                json!({"sql": null}),
                "query: sql: Invalid input: expected string, received null",
            ),
            (
                "query",
                json!({"sql": 1.5, "extra": 1}),
                "query: sql: Invalid input: expected string, received number",
            ),
            (
                "list_tables",
                json!({"schema": null}),
                "list_tables: schema: Invalid input: expected string, received null",
            ),
            (
                "describe_table",
                json!({"table": 1, "schema": 2}),
                "describe_table: table: Invalid input: expected string, received number, schema: Invalid input: expected string, received number",
            ),
            (
                "search_schema",
                json!({"pattern": "x", "type": 1, "schema": false}),
                "search_schema: type: Invalid input: expected string, received number, schema: Invalid input: expected string, received boolean",
            ),
            (
                "search_schema",
                json!({"type": 1}),
                "search_schema: pattern: Invalid input: expected string, received undefined, type: Invalid input: expected string, received number",
            ),
            (
                "search_schema",
                json!({"schema": false, "type": 1, "pattern": 2}),
                "search_schema: pattern: Invalid input: expected string, received number, type: Invalid input: expected string, received number, schema: Invalid input: expected string, received boolean",
            ),
            (
                "explain",
                json!({}),
                "explain: sql: Invalid input: expected string, received undefined",
            ),
        ];
        for (tool, args, issues) in cases {
            assert_eq!(
                h.call(tool, args.clone()).await,
                error(&format!("{prefix} {issues}")),
                "{tool} {args}"
            );
        }
        assert!(h.calls().is_empty());
        assert!(h.audit().is_empty());
    }

    #[tokio::test]
    async fn absent_arguments_are_an_empty_object() {
        let h = Harness::new("read");
        assert_eq!(
            call(&h.state, "query", None).await,
            Some(error(
                "Input validation error: Invalid arguments for tool query: sql: Invalid input: expected string, received undefined"
            ))
        );
        let (_, is_error) = call(&h.state, "list_tables", None).await.unwrap();
        assert!(!is_error);
        assert_eq!(h.calls(), ["list_tables \"\""]);
    }

    #[tokio::test]
    async fn blank_required_text_is_refused_before_connecting() {
        let state = unavailable();
        let cases = [
            ("query", json!({"sql": "   "}), "sql is required"),
            ("explain", json!({"sql": " ;; "}), "sql is required"),
            ("explain", json!({"sql": "\t;\n"}), "sql is required"),
            (
                "describe_table",
                json!({"table": "   "}),
                "table is required",
            ),
            (
                "search_schema",
                json!({"pattern": "  "}),
                "pattern is required",
            ),
            (
                "search_schema",
                json!({"pattern": "x", "type": "foo"}),
                "type must be \"table\" or \"column\" (or omitted for both)",
            ),
            (
                "search_schema",
                json!({"pattern": "x", "type": "Table"}),
                "type must be \"table\" or \"column\" (or omitted for both)",
            ),
        ];
        for (tool, args, message) in cases {
            assert_eq!(
                call(&state, tool, args.as_object()).await,
                Some(error(message)),
                "{tool} {args}"
            );
        }
    }

    #[tokio::test]
    async fn an_unavailable_connection_is_reported_by_every_tool() {
        let state = unavailable();
        let message = "connection \"default\" unavailable: connect ECONNREFUSED 127.0.0.1:1";
        let cases = [
            ("query", json!({"sql": "SELECT 1"})),
            ("list_tables", json!({})),
            ("describe_table", json!({"table": "widgets"})),
            ("search_schema", json!({"pattern": "w", "type": "table"})),
            ("explain", json!({"sql": "SELECT 1"})),
        ];
        for (tool, args) in cases {
            assert_eq!(
                call(&state, tool, args.as_object()).await,
                Some(error(message)),
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn query_refuses_what_the_permissions_deny() {
        let h = Harness::new("read");
        let cases = [
            (
                "DELETE FROM widgets WHERE id = 1",
                "operation \"delete\" is not permitted (allowed: read)",
            ),
            (
                "SELECT 1; DROP TABLE widgets",
                "only one statement per call is allowed",
            ),
        ];
        for (sql, message) in cases {
            assert_eq!(
                h.call("query", json!({"sql": sql})).await,
                error(message),
                "{sql}"
            );
        }
        let h = Harness::new("create,update");
        assert_eq!(
            h.call("query", json!({"sql": "UPDATE widgets SET name = 'x'"}))
                .await,
            error(
                "UPDATE/DELETE without a WHERE clause is not permitted on this connection (set allow_unfiltered_writes to override)"
            )
        );
        assert!(h.calls().is_empty());
        assert!(h.audit().is_empty());
    }

    #[tokio::test]
    async fn catalog_tools_and_explain_need_read_permission() {
        let h = Harness::new("create");
        let denied = error("read is not permitted on connection \"default\"");
        let cases = [
            ("list_tables", json!({})),
            ("describe_table", json!({"table": "widgets"})),
            ("search_schema", json!({"pattern": "w"})),
            ("explain", json!({"sql": "SELECT 1"})),
        ];
        for (tool, args) in cases {
            assert_eq!(h.call(tool, args).await, denied, "{tool}");
        }
        // query has no read gate of its own: authorize refuses the SELECT.
        assert_eq!(
            h.call("query", json!({"sql": "SELECT 1"})).await,
            error("operation \"read\" is not permitted (allowed: create)")
        );
        assert!(h.calls().is_empty());
    }

    #[tokio::test]
    async fn query_reads_rows_or_writes_by_what_the_statement_returns() {
        let h = Harness::new("read,create");
        assert_eq!(
            h.call("query", json!({"sql": "SELECT n FROM t"})).await,
            (
                "{\n  \"columns\": [\n    \"n\"\n  ],\n  \"rows\": [\n    {\n      \"n\": 1\n    }\n  ],\n  \"row_count\": 1\n}"
                    .to_owned(),
                false
            )
        );
        assert_eq!(
            h.call("query", json!({"sql": "INSERT INTO t VALUES (1)"}))
                .await,
            (
                "{\n  \"rows\": [],\n  \"row_count\": 0,\n  \"rows_affected\": 3\n}".to_owned(),
                false
            )
        );
        let (_, is_error) = h
            .call(
                "query",
                json!({"sql": "INSERT INTO t VALUES (1) RETURNING n"}),
            )
            .await;
        assert!(!is_error);
        assert_eq!(
            h.calls(),
            [
                "run_read SELECT n FROM t",
                "run_write INSERT INTO t VALUES (1)",
                "run_read INSERT INTO t VALUES (1) RETURNING n",
            ]
        );
    }

    #[tokio::test]
    async fn query_passes_the_statement_untrimmed() {
        let h = Harness::new("read");
        h.call("query", json!({"sql": "  SELECT 1;  "})).await;
        assert_eq!(h.calls(), ["run_read   SELECT 1;  "]);
        assert_eq!(h.audit()[0]["sql"], "  SELECT 1;  ");
    }

    #[tokio::test]
    async fn catalog_tools_pass_their_arguments_through() {
        let h = Harness::new("read");
        assert_eq!(
            h.call("list_tables", json!({"schema": "public"})).await,
            (
                "{\n  \"columns\": [\n    \"table_name\"\n  ],\n  \"rows\": [\n    {\n      \"table_name\": \"widgets\"\n    }\n  ],\n  \"row_count\": 1\n}"
                    .to_owned(),
                false
            )
        );
        let (text, is_error) = h
            .call("describe_table", json!({"table": " widgets "}))
            .await;
        assert!(!is_error);
        assert!(
            text.starts_with("{\n  \"columns\": {\n    \"columns\": [\n"),
            "{text}"
        );
        assert_eq!(
            h.call(
                "search_schema",
                json!({"pattern": "w", "type": "column", "schema": "s"})
            )
            .await,
            (
                "{\n  \"tables\": {\n    \"rows\": [],\n    \"row_count\": 0\n  }\n}".to_owned(),
                false
            )
        );
        h.call("search_schema", json!({"pattern": " w%"})).await;
        h.call("describe_table", json!({"table": "t", "schema": "s"}))
            .await;
        assert_eq!(
            h.calls(),
            [
                "list_tables \"public\"",
                "describe_table \" widgets \" \"\"",
                "search_schema \"w\" \"column\" \"s\"",
                "search_schema \" w%\" \"\" \"\"",
                "describe_table \"t\" \"s\"",
            ]
        );
        // Catalog calls run fixed SQL and are not audited.
        assert!(h.audit().is_empty());
    }

    #[tokio::test]
    async fn describe_table_reports_a_table_it_cannot_find() {
        let h = Harness::new("read");
        assert_eq!(
            h.call("describe_table", json!({"table": "missing"})).await,
            error("table \"missing\" not found; try search_schema")
        );
        assert_eq!(
            h.call(
                "describe_table",
                json!({"table": "missing", "schema": "sales"})
            )
            .await,
            error("table \"missing\" not found in schema \"sales\"; try search_schema")
        );
        // A blank schema counts as none.
        assert_eq!(
            h.call(
                "describe_table",
                json!({"table": "missing", "schema": "  "})
            )
            .await,
            error("table \"missing\" not found; try search_schema")
        );
        // A table that exists still gets its sections.
        let (text, is_error) = h.call("describe_table", json!({"table": "widgets"})).await;
        assert!(!is_error);
        assert!(
            text.starts_with("{\n  \"columns\": {\n    \"columns\": [\n"),
            "{text}"
        );
        assert_eq!(
            h.calls(),
            [
                "describe_table \"missing\" \"\"",
                "describe_table \"missing\" \"sales\"",
                "describe_table \"missing\" \"  \"",
                "describe_table \"widgets\" \"\"",
            ]
        );
        // Catalog calls are not audited.
        assert!(h.audit().is_empty());
    }

    #[tokio::test]
    async fn explain_plans_the_statement_without_its_trailing_semicolons() {
        let h = Harness::new("read");
        assert_eq!(
            h.call("explain", json!({"sql": "  SELECT 1; ;\n"})).await,
            (
                "{\n  \"columns\": [\n    \"QUERY PLAN\"\n  ],\n  \"rows\": [\n    {\n      \"QUERY PLAN\": \"Result\"\n    }\n  ],\n  \"row_count\": 1\n}"
                    .to_owned(),
                false
            )
        );
        assert_eq!(h.calls(), ["explain SELECT 1"]);
        let audit = h.audit();
        assert_eq!(audit[0]["tool"], "explain");
        assert_eq!(audit[0]["sql"], "SELECT 1");
        assert_eq!(audit[0]["op"], "read");
    }

    #[tokio::test]
    async fn explain_only_supports_read_statements() {
        let h = Harness::new("read,create,delete");
        for sql in [
            "INSERT INTO t VALUES (1)",
            "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM d",
        ] {
            assert_eq!(
                h.call("explain", json!({"sql": sql})).await,
                error("explain only supports read statements"),
                "{sql}"
            );
        }
        assert_eq!(
            h.call("explain", json!({"sql": "DELETE FROM t"})).await,
            error(
                "UPDATE/DELETE without a WHERE clause is not permitted on this connection (set allow_unfiltered_writes to override)"
            )
        );
        assert!(h.calls().is_empty());
        assert!(h.audit().is_empty());
    }

    #[tokio::test]
    async fn adapter_errors_are_reported_as_query_failures() {
        let h = Harness::failing("read,create", "relation \"nope\" does not exist");
        let failed = error("query failed: relation \"nope\" does not exist");
        let cases = [
            ("query", json!({"sql": "SELECT * FROM nope"})),
            ("query", json!({"sql": "INSERT INTO nope VALUES (1)"})),
            ("list_tables", json!({})),
            ("describe_table", json!({"table": "nope"})),
            ("search_schema", json!({"pattern": "nope"})),
            ("explain", json!({"sql": "SELECT * FROM nope"})),
        ];
        for (tool, args) in cases {
            assert_eq!(h.call(tool, args).await, failed, "{tool}");
        }
        assert_eq!(h.calls().len(), 6);
    }

    #[tokio::test]
    async fn each_statement_run_is_audited_once() {
        let h = Harness::new("read,create");
        h.call("query", json!({"sql": "SELECT n FROM t"})).await;
        h.call("query", json!({"sql": "INSERT INTO t VALUES (1)"}))
            .await;
        let audit = h.audit();
        assert_eq!(audit.len(), 2);

        let keys = |line: &Value| {
            line.as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&audit[0]),
            [
                "connection",
                "tool",
                "op",
                "sql",
                "rows",
                "duration_ms",
                "ts"
            ]
        );
        assert_eq!(audit[0]["connection"], "default");
        assert_eq!(audit[0]["tool"], "query");
        assert_eq!(audit[0]["op"], "read");
        assert_eq!(audit[0]["sql"], "SELECT n FROM t");
        assert_eq!(audit[0]["rows"], 1);
        assert!(audit[0]["duration_ms"].is_u64());

        assert_eq!(
            keys(&audit[1]),
            [
                "connection",
                "tool",
                "op",
                "sql",
                "rows",
                "rows_affected",
                "duration_ms",
                "ts"
            ]
        );
        assert_eq!(audit[1]["op"], "create");
        assert_eq!(audit[1]["rows"], 0);
        assert_eq!(audit[1]["rows_affected"], 3);
    }

    #[tokio::test]
    async fn a_failed_statement_is_audited_with_its_error() {
        let h = Harness::failing("read", "boom");
        h.call("query", json!({"sql": "SELECT 1"})).await;
        let audit = h.audit();
        let keys: Vec<_> = audit[0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "connection",
                "tool",
                "op",
                "sql",
                "duration_ms",
                "error",
                "ts"
            ]
        );
        assert_eq!(audit[0]["error"], "boom");
    }

    /// Ops are listed in the order the classifier found them, as the
    /// TypeScript did.
    #[tokio::test]
    async fn a_data_modifying_cte_is_audited_with_every_op() {
        let h = Harness::new("read,delete");
        let read_first =
            "WITH x AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM x)";
        let delete_first = "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM d";
        for sql in [read_first, delete_first] {
            assert!(!h.call("query", json!({"sql": sql})).await.1, "{sql}");
        }
        assert_eq!(
            h.calls(),
            [
                format!("run_read {read_first}"),
                format!("run_read {delete_first}")
            ]
        );
        let audit = h.audit();
        assert_eq!(audit[0]["op"], "read,delete");
        assert_eq!(audit[1]["op"], "delete,read");
    }

    #[tokio::test]
    async fn without_an_auditor_statements_still_run() {
        let adapter = Arc::new(FakeAdapter {
            cfg: pg_cfg("read"),
            error: None,
            calls: Mutex::default(),
        });
        let opened = adapter.clone();
        let opener: Opener = Arc::new(move |_, _| {
            let adapter: Arc<dyn DbAdapter> = opened.clone();
            Box::pin(async move { Ok(adapter) })
        });
        let state = ToolState::new(
            Arc::new(Connection::with_opener(pg_cfg("read"), opener)),
            None,
        );
        let args = json!({"sql": "SELECT 1"});
        let (_, is_error) = call(&state, "query", args.as_object()).await.unwrap();
        assert!(!is_error);
    }

    #[tokio::test]
    async fn an_unknown_tool_is_none() {
        let h = Harness::new("read");
        assert_eq!(call(&h.state, "nope", None).await, None);
        assert_eq!(
            call(&h.state, "Query", Some(&JsonObject::new())).await,
            None
        );
    }

    #[test]
    fn tool_definitions_match_the_typescript_tools_list() {
        let cfg = cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_HOST", "127.0.0.1"),
            ("DB_PORT", "1"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PERMISSIONS", "read,create"),
        ]);
        let tools = serde_json::to_string(&tool_definitions(&cfg)).unwrap();
        assert_eq!(
            tools,
            include_str!("../tests/fixtures/tools_list.json").trim_end()
        );
    }

    #[test]
    fn conn_description_names_the_target_and_permissions() {
        assert_eq!(
            conn_description(&pg_cfg("read,create")),
            "Connection: postgres (read, create)."
        );
        let named = cfg(&[
            ("DB_DRIVER", "sqlserver"),
            ("DB_DSN", "sqlserver://h?database=x"),
            ("DB_NAME", "sales"),
            ("DB_PERMISSIONS", "delete,read"),
        ]);
        assert_eq!(
            conn_description(&named),
            "Connection: sqlserver sales (read, delete)."
        );
        let sid = cfg(&[
            ("DB_DRIVER", "oracle"),
            ("DB_HOST", "h"),
            ("DB_USER", "u"),
            ("DB_ORACLE_SID", "ORCL"),
        ]);
        assert_eq!(conn_description(&sid), "Connection: oracle ORCL (read).");
    }
}
