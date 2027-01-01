//! Oracle through the pure Rust oracledb Thin driver. Connections use a host
//! and port with a service name or SID. Wallets and TNS aliases are unsupported.
//!
//! Each request runs on Tokio's blocking pool with a per-connection call
//! timeout. Reads fetch one extra row to detect truncation. DML stays on one
//! connection through the affected-row check and commit or rollback.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use oracledb::{
    Connection, FromDbValue, JsonValue, OracleNumber, Pool, PoolConfig, Row, ToDbValue,
};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedConfig;
use crate::db::normalize::{Cell, raw_json};
use crate::db::oracle_values::{
    OracleKind, connect_hint, explain_hint, is_verifier_unsupported, kind_of, number_cell,
    timestamp_cell,
};
use crate::db::rows::{RawRow, RowCollector, affected_result, unique_column_names};
use crate::db::{DbAdapter, ExecutionOptions, QueryResult, SectionResult};
use crate::drivers::SqlDriver;
use crate::dsn::{DsnParts, oracle_connect_string, parse_dsn};
use crate::errors::error_message;
use crate::json::{float_value, from_parsed_json};
use crate::permissions::StatementPlan;

/// Grow the pool on demand; `open` checks out the first connection.
/// PoolConfig has no idle timeout; idle sessions stay open until pool close.
const MIN_CONNECTIONS: usize = 0;
const MAX_CONNECTIONS: usize = 5;

/// Ping every reused connection to detect closed idle sockets before a query.
const PING_INTERVAL: Duration = Duration::ZERO;

/// Bound driver buffers independently of the total row limit.
const MAX_FETCH_ROWS: u32 = 100;

/// Oracle's listener port, where a DSN that names no port connects.
const DEFAULT_PORT: u16 = 1521;

/// A missing port parses as zero. Supply Oracle's default before connecting.
fn connect_string(parts: &DsnParts) -> String {
    if parts.port != 0 {
        return oracle_connect_string(parts);
    }
    oracle_connect_string(&DsnParts {
        port: DEFAULT_PORT,
        ..parts.clone()
    })
}

/// What DBMS_XPLAN shows of the plan EXPLAIN PLAN just wrote.
const PLAN_SQL: &str = "SELECT plan_table_output FROM TABLE(DBMS_XPLAN.DISPLAY())";

/// The Oracle [`DbAdapter`]: a pool of oracledb connections.
pub struct OracleAdapter {
    cfg: ResolvedConfig,
    /// None once closed. Each call holds a handle of its own while it runs,
    /// so the pool closes once the last of them ends.
    pool: Mutex<Option<Arc<Pool>>>,
    /// Queue excess callers here. The driver can leave a waiter asleep
    /// when a returned connection needs a ping before reuse.
    connection_slots: Arc<Semaphore>,
}

impl OracleAdapter {
    /// Authenticate before handing the pool to the adapter cache.
    pub async fn open(cfg: ResolvedConfig, dsn: &str) -> Result<Self> {
        let parts = parse_dsn(SqlDriver::Oracle, dsn)?;
        let connect_string = connect_string(&parts);
        let ping_timeout = cfg.timeout.min(Duration::from_secs(5));
        let pool = blocking(move || {
            let config = PoolConfig::default()
                .set_credentials(&parts.user, &parts.password)
                .set_connect_string(&connect_string)
                .map_err(connect_error)?
                .set_ping_timeout(ping_timeout)
                .set_min_connections(MIN_CONNECTIONS)
                .set_max_connections(MAX_CONNECTIONS)
                .set_ping_interval(Some(PING_INTERVAL));
            let pool = oracledb::create_pool(config).map_err(connect_error)?;
            pool.acquire()
                .map_err(connect_error)?
                .close()
                .map_err(connect_error)?;
            Ok(pool)
        })
        .await?;
        Ok(OracleAdapter {
            cfg,
            pool: Mutex::new(Some(Arc::new(pool))),
            connection_slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        })
    }

    fn pool(&self) -> Result<Arc<Pool>> {
        match &*self.pool.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(pool) => Ok(pool.clone()),
            None => bail!("pool is not open"),
        }
    }

    /// Borrows a connection with the query timeout applied and runs `work`
    /// on it. The driver has no public break handle. Its socket timeout
    /// interrupts blocked I/O, and the worker retains both the checkout and
    /// permit until the call finishes and the driver ends the request.
    async fn with_connection<T, F>(&self, cancel: CancellationToken, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, &CancellationToken) -> Result<T> + Send + 'static,
    {
        // Dropping the async caller must also stop a detached blocking task
        // from starting a statement or committing it. This token is per call.
        let _cancel_on_drop = cancel.clone().drop_guard();
        check_cancelled(&cancel)?;
        let pool = self.pool()?;
        let timeout = self.cfg.timeout;
        let slot = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Oracle request cancelled"),
            slot = self.connection_slots.clone().acquire_owned() => slot?,
        };
        blocking(move || {
            check_cancelled(&cancel)?;
            let mut conn = pool.acquire().map_err(connect_error)?;
            let result = conn
                .set_call_timeout(Some(timeout))
                .map_err(oracle_error)
                .and_then(|()| check_cancelled(&cancel))
                .and_then(|()| work(&conn, &cancel));
            // end_request rolls back any open transaction (EXPLAIN PLAN,
            // SELECT FOR UPDATE); the pool discards failed returns.
            let _ = conn.close();
            // Dropped once the connection is back: the pool handle so that if
            // the pool was closed meanwhile this last handle can close it, the
            // slot so that a call let in by it never finds all five busy.
            drop(pool);
            drop(slot);
            result
        })
        .await
    }

    async fn query_rows(
        &self,
        sql: String,
        params: Vec<String>,
        mut collector: RowCollector,
        cancel: CancellationToken,
    ) -> Result<QueryResult> {
        self.with_connection(cancel, move |conn, cancel| {
            read_rows(conn, &sql, &params, &mut collector, cancel)?;
            Ok(collector.finish())
        })
        .await
    }

    /// A single checkout for all sections, with independent row and byte caps.
    async fn sections(&self, sections: Vec<CatalogSection>) -> Result<SectionResult> {
        let cfg = self.cfg.clone();
        self.with_connection(CancellationToken::new(), move |conn, cancel| {
            let mut out = Vec::with_capacity(sections.len());
            for s in sections {
                let mut collector = RowCollector::new(&cfg);
                read_rows(conn, &s.q, &s.args, &mut collector, cancel)
                    .map_err(|err| anyhow!("{}: {}", s.key, error_message(&err)))?;
                out.push((s.key.to_owned(), collector.finish()));
            }
            Ok(SectionResult(out))
        })
        .await
    }
}

#[async_trait::async_trait]
impl DbAdapter for OracleAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn execute(
        &self,
        sql: &str,
        plan: &StatementPlan,
        options: &ExecutionOptions,
    ) -> Result<QueryResult> {
        check_cancelled(&options.cancel)?;
        let sql = statement_sql(sql).to_owned();
        let cancel = options.cancel.child_token();
        if !plan.writes {
            if options.guarded() {
                bail!("rows affected guards require a write");
            }
            let collector = RowCollector::for_query(&self.cfg, options);
            return self.query_rows(sql, vec![], collector, cancel).await;
        }
        if plan.returns_rows {
            bail!("Oracle RETURNING is not supported");
        }
        let secondary_write = plan.has_secondary_write;
        if secondary_write && options.guarded() {
            bail!("cannot guard an Oracle statement with secondary writes");
        }
        let options = ExecutionOptions {
            cancel: cancel.clone(),
            ..options.clone()
        };
        self.with_connection(cancel, move |conn, cancel| {
            let mut statement = conn
                .statement(&sql)
                .and_then(|builder| builder.build())
                .map_err(oracle_error)?;
            if statement.is_dml_returning() {
                bail!("Oracle RETURNING is not supported");
            }
            // DDL can commit implicitly and PL/SQL can control its own
            // transaction. Only DML supplies a count we can guard safely.
            if !statement.is_dml() {
                bail!("Oracle writes require a DML statement");
            }
            check_cancelled(cancel)?;
            let affected = statement
                .execute(&[])
                .map(|r| r.rows_affected())
                .map_err(oracle_error);
            let mut result = finish_write(
                affected,
                &options,
                || conn.commit().map_err(oracle_error),
                || conn.rollback().map_err(oracle_error),
            )?;
            if secondary_write {
                result.rows_affected = None;
            }
            Ok(result)
        })
        .await
    }

    async fn list_schemas(&self) -> Result<QueryResult> {
        self.query_rows(
            SCHEMAS_SQL.to_owned(),
            vec![],
            RowCollector::new(&self.cfg),
            CancellationToken::new(),
        )
        .await
    }

    async fn relationships(&self) -> Result<QueryResult> {
        self.query_rows(
            foreign_keys_sql(""),
            vec![],
            RowCollector::new(&self.cfg),
            CancellationToken::new(),
        )
        .await
    }

    async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
        let tables = tables_section(schema, TableFilter::All);
        self.query_rows(
            tables.q,
            tables.args,
            RowCollector::new(&self.cfg),
            CancellationToken::new(),
        )
        .await
    }

    async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
        self.sections(oracle_describe(
            &table.to_uppercase(),
            &schema.to_uppercase(),
        ))
        .await
    }

    async fn search_schema(
        &self,
        pattern: &str,
        kind: &str,
        schema: &str,
    ) -> Result<SectionResult> {
        self.sections(oracle_search(pattern, kind, schema)).await
    }

    /// EXPLAIN PLAN writes into PLAN_TABLE and DBMS_XPLAN reads it back, but
    /// those rows are session-private: both statements run on the same
    /// connection.
    async fn explain(&self, sql: &str) -> Result<QueryResult> {
        let explain = format!("EXPLAIN PLAN FOR {}", statement_sql(sql));
        let mut collector = RowCollector::new(&self.cfg);
        self.with_connection(CancellationToken::new(), move |conn, cancel| {
            let planned = conn
                .execute(&explain, &[])
                .map_err(oracle_error)
                .and_then(|_| read_rows(conn, PLAN_SQL, &[], &mut collector, cancel));
            match planned {
                Ok(()) => Ok(collector.finish()),
                Err(err) => Err(anyhow!(explain_hint(&error_message(&err)))),
            }
        })
        .await
    }

    async fn probe(&self) -> Result<String> {
        self.with_connection(CancellationToken::new(), |conn, cancel| {
            if let Some(banner) = version_banner(conn) {
                return Ok(banner);
            }
            check_cancelled(cancel)?;
            conn.query("SELECT 1 FROM DUAL", &[])
                .map_err(oracle_error)?;
            Ok("oracle (version not readable by this user)".to_owned())
        })
        .await
    }

    /// Close the pool after the last active checkout returns.
    async fn close(&self) {
        let pool = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pool) = pool {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut pool) = Arc::try_unwrap(pool) {
                    let _ = pool.close();
                }
            })
            .await;
        }
    }
}

/// Runs synchronous oracledb calls on tokio's blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| anyhow!("{err}"))?
}

/// Oracle SQL sent via the driver omits the SQL*Plus terminator.
fn statement_sql(sql: &str) -> &str {
    sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace())
}

fn check_cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        bail!("Oracle request cancelled");
    }
    Ok(())
}

/// The guard and commit must run in the same blocking task as the DML.
/// After a failed commit a rollback cannot prove what the server persisted.
fn finish_write(
    affected: Result<u64>,
    options: &ExecutionOptions,
    commit: impl FnOnce() -> Result<()>,
    rollback: impl FnOnce() -> Result<()>,
) -> Result<QueryResult> {
    let checked = affected.and_then(|count| {
        options.check_affected(Some(count))?;
        Ok(count)
    });
    match checked {
        Ok(count) => {
            commit().map_err(|err| {
                anyhow!(
                    "Oracle commit failed; write outcome unknown, verify before retrying: {err}"
                )
            })?;
            Ok(affected_result(Some(count)))
        }
        Err(err) => {
            if let Err(rollback_err) = rollback() {
                bail!("{err}; Oracle rollback failed: {rollback_err}");
            }
            Err(err)
        }
    }
}

/// Consume at most one row past the cap, in bounded batches.
fn read_rows(
    conn: &Connection,
    sql: &str,
    params: &[String],
    collector: &mut RowCollector,
    cancel: &CancellationToken,
) -> Result<()> {
    let batch = fetch_rows(collector.read_size());
    let binds: Vec<&dyn ToDbValue> = params.iter().map(|p| p as &dyn ToDbValue).collect();
    let statement = conn
        .statement(sql)
        .and_then(|builder| builder.fetch_array_size(batch).prefetch_rows(batch).build())
        .map_err(oracle_error)?;
    if !statement.is_query() {
        bail!("Oracle read requires a query");
    }
    check_cancelled(cancel)?;
    let mut cursor = statement.query(&binds).map_err(oracle_error)?;
    let names: Vec<String> = cursor
        .columns()
        .iter()
        .map(|m| m.name().to_owned())
        .collect();
    let kinds: Vec<OracleKind> = cursor
        .columns()
        .iter()
        .map(|m| kind_of(m.db_type().name()))
        .collect();
    let names = unique_column_names(&names);
    collector.set_columns(names.clone());
    loop {
        check_cancelled(cancel)?;
        let Some(row) = cursor.next() else {
            break;
        };
        let row = row.map_err(oracle_error)?;
        let mut cells = RawRow::with_capacity(names.len());
        for (index, (name, kind)) in names.iter().zip(&kinds).enumerate() {
            cells.insert(name.clone(), cell(&row, index, kind).map_err(oracle_error)?);
        }
        if !collector.add(&cells) {
            break;
        }
    }
    Ok(())
}

/// Clamp before narrowing, even for an effectively unlimited DB_MAX_ROWS.
fn fetch_rows(read_size: usize) -> u32 {
    read_size.clamp(1, MAX_FETCH_ROWS as usize) as u32
}

/// Decode by column kind, preserving SQL NULL for every type.
fn cell(row: &Row, index: usize, kind: &OracleKind) -> Result<Cell, oracledb::Error> {
    fn read<'a, T: FromDbValue<'a>>(
        row: &'a Row,
        index: usize,
        convert: impl FnOnce(T) -> Cell,
    ) -> Result<Cell, oracledb::Error> {
        Ok(row.get::<Option<T>>(index)?.map_or(Cell::Null, convert))
    }
    match kind {
        OracleKind::Number => read(row, index, |n: OracleNumber| number_cell(&n.to_string())),
        OracleKind::BinaryFloat => read(row, index, |x: f32| Cell::Number(x.into())),
        OracleKind::BinaryDouble => read(row, index, Cell::Number),
        OracleKind::Text => read(row, index, Cell::Text),
        OracleKind::Timestamp => read(row, index, timestamp_cell),
        OracleKind::Bytes => read(row, index, Cell::Bytes),
        OracleKind::Boolean => read(row, index, Cell::Bool),
        OracleKind::Json => read(row, index, json_cell),
        // Every type reads a NULL as None, and reading a value as a type it
        // is not fails: so a failure means the value is not NULL.
        OracleKind::Unsupported(name) => match row.get::<Option<bool>>(index) {
            Ok(None) => Ok(Cell::Null),
            _ => Ok(unsupported(name)),
        },
    }
}

fn unsupported(type_name: &str) -> Cell {
    Cell::Text(format!("<unsupported type {type_name}>"))
}

/// Top-level OSON strings, bytes and timestamps use the same conversion and
/// preview limits as their standalone counterparts.
fn json_cell(value: JsonValue) -> Cell {
    match value {
        JsonValue::String(s) => Cell::Text(s),
        JsonValue::Raw(bytes) => Cell::Bytes(bytes),
        JsonValue::Timestamp(t) => timestamp_cell(t),
        other => Cell::Json(json_value(other)),
    }
}

/// Keep OSON decimals exact using the shared JSON number policy. The driver
/// returns objects in hash maps, so sort by field name for stable output.
fn json_value(value: JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Boolean(b) => Value::Bool(b),
        JsonValue::Number(n) => {
            let text = n.to_string();
            match text.parse::<serde_json::Number>() {
                Ok(n) => from_parsed_json(Value::Number(n)),
                Err(_) => Value::String(text),
            }
        }
        JsonValue::BinaryFloat(x) => float_value(x.into()),
        JsonValue::BinaryDouble(x) => float_value(x),
        JsonValue::String(s) => Value::String(s),
        JsonValue::Timestamp(t) => raw_json(&timestamp_cell(t)),
        JsonValue::Raw(bytes) => raw_json(&Cell::Bytes(bytes)),
        JsonValue::JsonId(bytes) => {
            Value::String(bytes.iter().map(|b| format!("{b:02x}")).collect())
        }
        JsonValue::JsonArray(items) => Value::Array(items.into_iter().map(json_value).collect()),
        JsonValue::JsonObject(fields) => {
            let mut fields: Vec<(String, JsonValue)> = fields.into_iter().collect();
            fields.sort_by(|(a, _), (b, _)| a.cmp(b));
            Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| (name, json_value(value)))
                    .collect(),
            )
        }
        JsonValue::IntervalDS(_) => raw_json(&unsupported(oracledb::DB_TYPE_INTERVAL_DS.name())),
        JsonValue::IntervalYM(_) => raw_json(&unsupported(oracledb::DB_TYPE_INTERVAL_YM.name())),
        JsonValue::Vector(_) => raw_json(&unsupported(oracledb::DB_TYPE_VECTOR.name())),
    }
}

/// v$version's first banner, unless it is empty or cannot be read (the view
/// needs a grant a least-privilege user may not hold).
fn version_banner(conn: &Connection) -> Option<String> {
    let row = conn
        .query_row(
            "SELECT banner AS version FROM v$version WHERE ROWNUM = 1",
            &[],
        )
        .ok()?;
    row.get::<Option<String>>(0)
        .ok()
        .flatten()
        .filter(|banner| !banner.is_empty())
}

/// The message for a driver error: the crate's own, then each cause it
/// does not already include (the I/O error behind "stream operation
/// failed", say).
fn oracle_message(err: &oracledb::Error) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !message.contains(&text) {
            message = format!("{message}: {text}");
        }
        source = cause.source();
    }
    message
}

fn oracle_error(err: oracledb::Error) -> anyhow::Error {
    anyhow!(oracle_message(&err))
}

/// Add connection hints to pool setup and checkout errors.
fn connect_error(err: oracledb::Error) -> anyhow::Error {
    anyhow!(connect_hint(
        &oracle_message(&err),
        is_verifier_unsupported(&err)
    ))
}

// --- catalog SQL ----------------------------------------------------------

const SCHEMAS_SQL: &str =
    "SELECT owner AS schema_name, CASE WHEN owner = USER THEN 1 ELSE 0 END AS is_default
    FROM (SELECT owner FROM all_objects WHERE object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW')
          UNION SELECT USER AS owner FROM dual)
    ORDER BY is_default DESC, owner";

/// One catalog query: the section it fills, its SQL and its parameters.
#[derive(Debug, PartialEq)]
struct CatalogSection {
    key: &'static str,
    q: String,
    args: Vec<String>,
}

fn section(key: &'static str, q: &str, args: &[&str]) -> CatalogSection {
    CatalogSection {
        key,
        q: q.to_owned(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
    }
}

enum TableFilter<'a> {
    All,
    Search(&'a str),
    Exact(&'a str),
}

/// Oracle treats an empty string bind as NULL, so NVL(:1, USER) scopes
/// every unqualified lookup to this account. A materialized view can have
/// both a TABLE and a MATERIALIZED VIEW entry; group before joining stats.
fn tables_section(schema: &str, filter: TableFilter<'_>) -> CatalogSection {
    let mut args = vec![schema.to_uppercase()];
    let (key, predicate) = match filter {
        TableFilter::All => ("tables", ""),
        TableFilter::Search(pattern) => {
            args.push(pattern.to_owned());
            (
                "tables",
                "AND LOWER(object_name) LIKE '%' || LOWER(:2) || '%'",
            )
        }
        TableFilter::Exact(table) => {
            args.push(table.to_owned());
            ("table", "AND object_name = :2")
        }
    };
    let q = format!(
        r#"SELECT o.owner AS table_schema, o.object_name AS table_name, o.table_type,
               t.num_rows AS estimated_rows, tc.comments AS "COMMENT"
        FROM (
            SELECT owner, object_name,
                   CASE WHEN COUNT(CASE WHEN object_type = 'MATERIALIZED VIEW' THEN 1 END) > 0
                        THEN 'MATERIALIZED VIEW'
                        WHEN MAX(object_type) = 'VIEW' THEN 'VIEW' ELSE 'BASE TABLE' END AS table_type
            FROM all_objects WHERE owner = NVL(:1, USER)
                AND object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW') {predicate}
            GROUP BY owner, object_name
        ) o
        LEFT JOIN all_tables t ON t.owner = o.owner AND t.table_name = o.object_name
        LEFT JOIN all_tab_comments tc ON tc.owner = o.owner AND tc.table_name = o.object_name
        ORDER BY o.object_name"#
    );
    CatalogSection { key, q, args }
}

fn oracle_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let owner = schema.to_uppercase();
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        secs.push(tables_section(schema, TableFilter::Search(pattern)));
    }
    if kind.is_empty() || kind == "column" {
        secs.push(section(
            "columns",
            "SELECT owner AS table_schema, table_name, column_name, data_type
             FROM all_tab_columns WHERE owner = NVL(:1, USER)
                AND LOWER(column_name) LIKE '%' || LOWER(:2) || '%' ORDER BY table_name, column_id",
            &[&owner, pattern],
        ));
    }
    secs
}

/// Both sides must be visible. Match by constraint owner as well as name,
/// then by position to avoid a cross product for composite keys.
fn foreign_keys_sql(filter: &str) -> String {
    format!("SELECT ac.constraint_name, ac.owner AS from_schema, ac.table_name AS from_table,
                    acc.column_name, rc.owner AS ref_schema, rc.table_name AS ref_table,
                    rcc.column_name AS ref_column
             FROM all_constraints ac
             JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name
             JOIN all_constraints rc ON rc.owner = ac.r_owner AND rc.constraint_name = ac.r_constraint_name
             JOIN all_cons_columns rcc ON rcc.owner = rc.owner AND rcc.constraint_name = rc.constraint_name
                  AND rcc.position = acc.position
             WHERE ac.constraint_type = 'R' {filter}
             ORDER BY CASE WHEN ac.owner = USER THEN 0 ELSE 1 END, ac.owner, ac.constraint_name, acc.position")
}

/// Expects table and schema already upper-cased. Only the requested end of
/// a foreign key is owner-filtered: the other end may be in another schema.
fn oracle_describe(table: &str, schema: &str) -> Vec<CatalogSection> {
    let args = [schema, table];
    vec![
        section(
            "columns",
            r#"SELECT c.column_name, c.data_type, c.nullable, c.data_length, c.data_precision, c.data_scale,
                      c.identity_column, cc.comments AS "COMMENT", c.data_default
               FROM all_tab_columns c
               LEFT JOIN all_col_comments cc ON cc.owner = c.owner AND cc.table_name = c.table_name
                    AND cc.column_name = c.column_name
               WHERE c.owner = NVL(:1, USER) AND c.table_name = :2 ORDER BY c.column_id"#,
            &args,
        ),
        section(
            "constraints",
            "SELECT ac.constraint_name, ac.constraint_type, acc.column_name, acc.position
             FROM all_constraints ac JOIN all_cons_columns acc
               ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name
             WHERE ac.owner = NVL(:1, USER) AND ac.table_name = :2 AND ac.constraint_type IN ('P', 'U')
             ORDER BY ac.constraint_name, acc.position",
            &args,
        ),
        section(
            "foreign_keys",
            &foreign_keys_sql("AND ac.owner = NVL(:1, USER) AND ac.table_name = :2"),
            &args,
        ),
        section(
            "referenced_by",
            &foreign_keys_sql("AND rc.owner = NVL(:1, USER) AND rc.table_name = :2"),
            &args,
        ),
        section(
            "indexes",
            "SELECT ai.index_name, ai.uniqueness, aic.column_name, aic.column_position
             FROM all_indexes ai JOIN all_ind_columns aic
               ON aic.index_owner = ai.owner AND aic.index_name = ai.index_name
             WHERE ai.table_owner = NVL(:1, USER) AND ai.table_name = :2
             ORDER BY ai.index_name, aic.column_position",
            &args,
        ),
        section(
            "checks",
            "SELECT constraint_name, status, search_condition FROM all_constraints
             WHERE owner = NVL(:1, USER) AND table_name = :2 AND constraint_type = 'C'
             ORDER BY constraint_name",
            &args,
        ),
        tables_section(schema, TableFilter::Exact(table)),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use oracledb::OracleTimestamp;
    use serde_json::json;

    use super::*;
    use crate::config::load_config;
    use crate::db::normalize::normalize;
    use crate::json::stringify_pretty;
    use crate::permissions::Op;

    fn options() -> ExecutionOptions {
        ExecutionOptions {
            compact: false,
            expected_rows_affected: None,
            max_rows_affected: None,
            max_rows: usize::MAX,
            cancel: CancellationToken::new(),
        }
    }

    fn plan(op: Op) -> StatementPlan {
        StatementPlan {
            ops: vec![op],
            writes: op != Op::Read,
            returns_rows: op == Op::Read,
            has_secondary_write: false,
        }
    }

    impl OracleAdapter {
        async fn run_read(&self, sql: &str) -> Result<QueryResult> {
            self.execute(sql, &plan(Op::Read), &options()).await
        }

        async fn run_write(&self, sql: &str) -> Result<QueryResult> {
            self.execute(sql, &plan(Op::Update), &options()).await
        }
    }

    /// An oracle config from DB_* variables on top of a minimal DSN setup.
    fn cfg_with(env: &[(&str, &str)]) -> ResolvedConfig {
        let mut vars = vec![("DB_DRIVER", "oracle"), ("DB_DSN", "oracle://h/db")];
        vars.extend_from_slice(env);
        load_config(|k| {
            vars.iter()
                .rev()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap()
    }

    fn keys(sections: &[CatalogSection]) -> Vec<&str> {
        sections.iter().map(|s| s.key).collect()
    }

    #[test]
    fn list_tables_scopes_and_groups_materialized_views_before_joining_stats() {
        let own = tables_section("", TableFilter::All);
        assert_eq!(own.args, [""]);
        assert!(own.q.contains("owner = NVL(:1, USER)"));
        assert!(own.q.contains("MATERIALIZED VIEW"));
        assert!(own.q.contains("GROUP BY owner, object_name"));
        assert!(own.q.contains("num_rows AS estimated_rows"));
        assert!(own.q.contains("all_tab_comments"));
        assert_eq!(tables_section("smoke", TableFilter::All).args, ["SMOKE"]);
        assert!(SCHEMAS_SQL.contains("FROM all_objects"));
    }

    #[test]
    fn relationships_pair_visible_columns_by_owner_and_position() {
        let sql = foreign_keys_sql("");
        assert!(!sql.contains(":1"));
        for field in [
            "ac.constraint_name",
            "AS from_schema",
            "AS from_table",
            "acc.column_name",
            "AS ref_schema",
            "AS ref_table",
            "AS ref_column",
        ] {
            assert!(sql.contains(field), "{field}");
        }
        assert!(sql.contains("rc.owner = ac.r_owner"));
        assert!(sql.contains("rcc.position = acc.position"));
        assert!(sql.contains("ac.constraint_type = 'R'"));
    }

    #[test]
    fn describe_scopes_all_sections_to_the_requested_table() {
        let order = [
            "columns",
            "constraints",
            "foreign_keys",
            "referenced_by",
            "indexes",
            "checks",
            "table",
        ];
        let own = oracle_describe("GADGETS", "");
        assert_eq!(keys(&own), order);
        assert!(own.iter().all(|s| s.args == ["", "GADGETS"]
            && s.q.contains("owner = NVL(:1, USER)")
            && s.q.contains("= :2")));
        assert!(own[0].q.contains("c.owner = NVL(:1, USER)"));
        assert!(own[0].q.contains("c.identity_column"));
        assert!(own[0].q.contains("all_col_comments"));
        assert!(own[2].q.contains("ac.owner = NVL(:1, USER)"));
        assert!(own[3].q.contains("rc.owner = NVL(:1, USER)"));
        assert!(own[5].q.contains("search_condition"));

        let owned = oracle_describe("GADGETS", "SMOKE");
        assert_eq!(keys(&owned), order);
        assert!(owned.iter().all(|s| s.args == ["SMOKE", "GADGETS"]));
    }

    #[test]
    fn search_upper_cases_the_schema_but_not_the_pattern() {
        let both = oracle_search("Wid", "", "smoke");
        assert_eq!(keys(&both), ["tables", "columns"]);
        assert!(both.iter().all(|s| s.args == ["SMOKE", "Wid"]));
        assert!(both[0].q.contains(" FROM all_objects "), "{}", both[0].q);
        assert!(
            both[1].q.contains(" FROM all_tab_columns "),
            "{}",
            both[1].q
        );

        let tables = oracle_search("Wid", "table", "");
        assert_eq!(keys(&tables), ["tables"]);
        assert_eq!(tables[0].args, ["", "Wid"]);
        assert!(tables[0].q.contains("owner = NVL(:1, USER)"));

        let columns = oracle_search("Wid", "column", "");
        assert_eq!(keys(&columns), ["columns"]);
        assert_eq!(columns[0].args, ["", "Wid"]);
        assert!(columns[0].q.contains("owner = NVL(:1, USER)"));

        assert!(oracle_search("Wid", "view", "").is_empty());
    }

    #[test]
    fn prefetch_and_array_sizes_are_bounded_independently_of_the_row_limit() {
        assert_eq!(fetch_rows(RowCollector::with_caps(5, 0, 0).read_size()), 6);
        assert_eq!(fetch_rows(100), 100);
        assert_eq!(fetch_rows(501), 100);
        assert_eq!(fetch_rows(usize::MAX), 100);
    }

    #[test]
    fn removes_sql_terminators_without_changing_a_literal() {
        assert_eq!(
            statement_sql("SELECT ';' FROM dual; ;\n"),
            "SELECT ';' FROM dual"
        );
        assert_eq!(statement_sql("UPDATE t SET v=';'"), "UPDATE t SET v=';'");
    }

    #[test]
    fn guards_and_cancellation_roll_back_instead_of_committing() {
        let mut opts = options();
        opts.expected_rows_affected = Some(1);
        let mut rollbacks = 0;
        let mut reject = |affected, opts: &ExecutionOptions| {
            finish_write(
                affected,
                opts,
                || panic!("committed"),
                || {
                    rollbacks += 1;
                    Ok(())
                },
            )
            .unwrap_err()
        };
        reject(Ok(0), &opts);
        opts.expected_rows_affected = None;
        opts.max_rows_affected = Some(1);
        reject(Ok(2), &opts);
        reject(Err(anyhow!("execution failed")), &opts);
        opts.cancel.cancel();
        assert!(reject(Ok(1), &opts).to_string().contains("cancelled"));
        assert_eq!(rollbacks, 4);
    }

    #[test]
    fn guarded_zero_is_a_count_and_commit_failure_is_uncertain() {
        let opts = ExecutionOptions {
            expected_rows_affected: Some(0),
            ..options()
        };
        let mut committed = false;
        let result = finish_write(
            Ok(0),
            &opts,
            || {
                committed = true;
                Ok(())
            },
            || panic!("rolled back"),
        )
        .unwrap();
        assert!(committed);
        assert_eq!(result.rows_affected, Some(0));
        let err = finish_write(
            Ok(0),
            &opts,
            || bail!("disconnected"),
            || panic!("rolled back"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("outcome unknown"), "{err}");
        assert!(err.to_string().contains("disconnected"));
    }

    fn number(text: &str) -> JsonValue {
        JsonValue::Number(text.parse().unwrap())
    }

    #[test]
    fn json_object_fields_come_in_name_order() {
        let object = JsonValue::JsonObject(HashMap::from([
            ("b".to_owned(), number("1")),
            ("a".to_owned(), number("2")),
            ("zz".to_owned(), number("3")),
            ("10".to_owned(), number("4")),
            ("2".to_owned(), number("5")),
            ("name".to_owned(), number("6")),
        ]));
        // The same order on every run, though not the stored one.
        assert_eq!(
            stringify_pretty(&json_value(object)),
            "{\n  \"10\": 4,\n  \"2\": 5,\n  \"a\": 2,\n  \"b\": 1,\n  \"name\": 6,\n  \"zz\": 3\n}"
        );
    }

    #[test]
    fn json_arrays_preserve_precision_and_use_shared_binary_format() {
        let t = OracleTimestamp::new_timestamp(2026, 7, 29, 12, 34, 56, 789_123_456);
        let value = JsonValue::JsonArray(vec![
            JsonValue::Null,
            JsonValue::Boolean(true),
            number("1.5"),
            number("12345678901234567890"),
            JsonValue::BinaryFloat(1.1),
            JsonValue::BinaryDouble(2.25),
            JsonValue::String("s".to_owned()),
            JsonValue::Raw(b"hi".to_vec()),
            JsonValue::JsonId(vec![0xab, 0x01]),
            JsonValue::Timestamp(t),
            JsonValue::IntervalYM(oracledb::OracleIntervalYM::new(1, 2)),
        ]);
        assert_eq!(
            json_value(value),
            json!([
                null,
                true,
                1.5,
                "12345678901234567890",
                1.100000023841858,
                2.25,
                "s",
                "0x6869",
                "ab01",
                "2026-07-29T12:34:56.789123456",
                "<unsupported type DB_TYPE_INTERVAL_YM>"
            ])
        );
    }

    #[test]
    fn json_numbers_never_pass_through_a_double() {
        for text in [
            "9007199254740993",
            "123456789123456000",
            "10000000000000000000",
            "0.1234567890123456789",
        ] {
            assert_eq!(json_cell(number(text)), Cell::Json(json!(text)));
        }
        assert_eq!(
            json_value(number("9007199254740991")),
            json!(9_007_199_254_740_991u64)
        );
    }

    #[test]
    fn a_json_column_holding_a_string_binary_or_date_is_normalised_as_one() {
        let long = "é".repeat(5);
        assert_eq!(json_cell(JsonValue::String(long.clone())), Cell::Text(long));
        assert_eq!(
            normalize(&json_cell(JsonValue::String("abcdef".to_owned())), 4),
            json!("abcd... [truncated, 6 bytes total]")
        );
        assert_eq!(
            json_cell(JsonValue::Raw(b"hi".to_vec())),
            Cell::Bytes(b"hi".to_vec())
        );
        let t = OracleTimestamp::new_utc_timestamp(2026, 7, 29, 12, 34, 56, 0);
        assert_eq!(
            json_cell(JsonValue::Timestamp(t)),
            Cell::Text("2026-07-29T12:34:56Z".to_owned())
        );
        assert_eq!(json_cell(number("7")), Cell::Json(json!(7)));
        assert_eq!(json_cell(JsonValue::Null), Cell::Json(Value::Null));
    }

    #[test]
    fn a_stream_error_names_its_cause() {
        let refused = || {
            oracledb::Error::from(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "Connection refused",
            ))
        };
        assert_eq!(
            oracle_message(&refused()),
            "stream operation failed: Connection refused"
        );
        assert_eq!(
            connect_error(refused()).to_string(),
            "stream operation failed: Connection refused"
        );
    }

    #[test]
    fn connect_string_uses_port_1521_when_the_dsn_names_no_port() {
        let at = |dsn: &str| connect_string(&parse_dsn(SqlDriver::Oracle, dsn).unwrap());
        assert_eq!(at("oracle://u:p@h/svc"), "h:1521/svc");
        assert_eq!(
            at("oracle://u:p@h/?SID=ORCL"),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=h)(PORT=1521))(CONNECT_DATA=(SID=ORCL)))"
        );
        assert_eq!(at("oracle://u:p@h:51521/svc"), "h:51521/svc");
    }

    #[tokio::test]
    async fn open_reads_the_dsn_first() {
        let Err(err) = OracleAdapter::open(cfg_with(&[]), "not a url").await else {
            panic!("opened");
        };
        assert_eq!(
            err.to_string(),
            "could not parse the connection string as a URL"
        );
    }

    #[tokio::test]
    async fn cancellation_and_returning_are_rejected_before_checkout() {
        let db = OracleAdapter {
            cfg: cfg_with(&[]),
            pool: Mutex::new(None),
            connection_slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        };
        let mut write = plan(Op::Delete);
        let opts = options();
        opts.cancel.cancel();
        let err = db
            .execute("DELETE FROM t WHERE id = 1", &write, &opts)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        write.returns_rows = true;
        let err = db
            .execute(
                "DELETE FROM t WHERE id = 1 RETURNING id INTO :1",
                &write,
                &options(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("RETURNING"), "{err}");
        db.close().await;
        let err = db.run_read("SELECT 1 FROM DUAL").await.unwrap_err();
        assert_eq!(err.to_string(), "pool is not open");
        // Closing again does nothing.
        db.close().await;
    }

    // --- live, against the R-ORA container --------------------------------
    //
    // TZ=America/New_York DB_MCP_TEST_ORACLE_DSN=oracle://smoke:smoke@127.0.0.1:51521/FREEPDB1 \
    //     cargo test --lib db::oracle -- --ignored

    fn live_dsn() -> String {
        std::env::var("DB_MCP_TEST_ORACLE_DSN").unwrap_or_else(|_| {
            panic!(
                "DB_MCP_TEST_ORACLE_DSN is not set: start Oracle Free (the R-ORA recipe) and set it, e.g. oracle://smoke:smoke@127.0.0.1:51521/FREEPDB1"
            )
        })
    }

    /// An adapter on the live database, with extra DB_* settings.
    async fn live(env: &[(&str, &str)]) -> OracleAdapter {
        let dsn = live_dsn();
        let mut vars = vec![("DB_DSN", dsn.as_str())];
        vars.extend_from_slice(env);
        OracleAdapter::open(cfg_with(&vars), &dsn).await.unwrap()
    }

    /// The live DSN with its path replaced.
    fn live_dsn_at(path: &str) -> String {
        let dsn = live_dsn();
        let host_end = dsn["oracle://".len()..]
            .find('/')
            .map_or(dsn.len(), |i| i + "oracle://".len());
        format!("{}{path}", &dsn[..host_end])
    }

    fn pretty<T: serde::Serialize>(result: &T) -> String {
        stringify_pretty(&serde_json::to_value(result).unwrap())
    }

    async fn assert_still_serves(db: &OracleAdapter) {
        let read = db.run_read("SELECT 7 AS n FROM dual").await.unwrap();
        assert_eq!(read.rows, [json!({"N": 7})]);
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_open_and_probe() {
        let db = live(&[]).await;
        let version = db.probe().await.unwrap();
        assert!(version.contains("Oracle"), "{version}");
        db.close().await;
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_open_reports_the_login_error() {
        let dsn = live_dsn().replacen(":smoke@", ":wrong@", 1);
        let Err(err) = OracleAdapter::open(cfg_with(&[]), &dsn).await else {
            panic!("opened with wrong credentials");
        };
        let message = err.to_string();
        assert!(message.contains("ORA-01017"), "{message}");
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_open_fails_when_nothing_listens() {
        let Err(err) = OracleAdapter::open(cfg_with(&[]), "oracle://u:p@127.0.0.1:1/svc").await
        else {
            panic!("opened on port 1");
        };
        let message = err.to_string();
        assert!(message.contains("refused"), "{message}");
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_run_read_preserves_column_order_and_values() {
        let db = live(&[]).await;
        // Rows 1 and 2 only: another test inserts and deletes row 98.
        let result = db
            .run_read("SELECT id, name FROM widgets WHERE id <= 2 ORDER BY id;")
            .await
            .unwrap();
        assert_eq!(result.columns.unwrap(), ["ID", "NAME"]);
        assert_eq!(
            result.rows,
            [json!({"ID":1,"NAME":"one"}), json!({"ID":2,"NAME":"two"})]
        );
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_wall_time_precision_and_per_call_limit() {
        let db = live(&[]).await;
        let opts = ExecutionOptions {
            max_rows: 1,
            ..options()
        };
        let result = db
            .execute(
                "SELECT DATE '0050-01-01' AS d, TIMESTAMP '2026-03-08 02:30:00.123456789' AS t
             FROM dual CONNECT BY level <= 2;",
                &plan(Op::Read),
                &opts,
            )
            .await
            .unwrap();
        assert_eq!(result.truncated, Some(true));
        assert_eq!(
            result.rows,
            [json!({"D": "0050-01-01T00:00:00", "T": "2026-03-08T02:30:00.123456789"})]
        );
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_the_row_cap_stops_a_large_read() {
        let db = live(&[("DB_MAX_ROWS", "5")]).await;
        let started = Instant::now();
        let result = db
            .run_read("SELECT level FROM dual CONNECT BY level <= 1000000")
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(result.row_count, 5);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("row limit"));
        assert_still_serves(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_write_commits_and_reports_rows_affected() {
        let db = live(&[]).await;
        let other = live(&[]).await;
        db.run_write("DELETE FROM widgets WHERE id = 98")
            .await
            .unwrap();
        let insert = db
            .execute(
                "INSERT INTO widgets (id, name) VALUES (98, 'live');",
                &plan(Op::Create),
                &ExecutionOptions {
                    expected_rows_affected: Some(1),
                    ..options()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            pretty(&insert),
            "{\n  \"rows\": [],\n  \"row_count\": 0,\n  \"rows_affected\": 1\n}"
        );
        // Committed: another pool's session sees it.
        let seen = other
            .run_read("SELECT name FROM widgets WHERE id = 98")
            .await
            .unwrap();
        assert_eq!(seen.rows, [json!({"NAME": "live"})]);
        let mismatch = db
            .execute(
                "UPDATE widgets SET name = 'bad' WHERE id = 98",
                &plan(Op::Update),
                &ExecutionOptions {
                    max_rows_affected: Some(0),
                    ..options()
                },
            )
            .await
            .unwrap_err();
        assert!(mismatch.to_string().contains("maximum"), "{mismatch}");
        let after = other
            .run_read("SELECT name FROM widgets WHERE id = 98 FOR UPDATE NOWAIT")
            .await
            .unwrap();
        assert_eq!(after.rows, seen.rows);
        let none = db
            .run_write("UPDATE widgets SET name = name WHERE id = -1")
            .await
            .unwrap();
        assert_eq!(none.rows_affected, Some(0));
        let delete = db
            .run_write("DELETE FROM widgets WHERE id = 98")
            .await
            .unwrap();
        assert_eq!(delete.rows_affected, Some(1));
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_read_releases_its_locks() {
        let db = live(&[]).await;
        let other = live(&[("DB_QUERY_TIMEOUT", "3s")]).await;
        let locked = db
            .run_read("SELECT id FROM widgets WHERE id = 1 FOR UPDATE")
            .await
            .unwrap();
        assert_eq!(locked.rows, [json!({"ID": 1})]);
        // Blocked until the call timeout if the lock were still held.
        let update = other
            .run_write("UPDATE widgets SET name = name WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(update.rows_affected, Some(1));
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_database_error_carries_the_ora_code() {
        let db = live(&[]).await;
        let read = db
            .run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert!(read.to_string().contains("ORA-00942"), "{read}");
        let write = db
            .run_write("DELETE FROM no_such_widget")
            .await
            .unwrap_err();
        assert!(write.to_string().contains("ORA-00942"), "{write}");
        assert_still_serves(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_explain_returns_the_plan_and_leaves_no_rows_behind() {
        let db = live(&[]).await;
        let plan = db.explain("SELECT id FROM widgets;").await.unwrap();
        assert_eq!(plan.columns, Some(vec!["PLAN_TABLE_OUTPUT".to_owned()]));
        assert!(plan.row_count > 0);
        let text: Vec<&str> = plan
            .rows
            .iter()
            .filter_map(|row| row["PLAN_TABLE_OUTPUT"].as_str())
            .collect();
        assert!(
            text.iter().any(|line| line.contains("SELECT STATEMENT")),
            "{text:?}"
        );
        // The connection went back with its PLAN_TABLE rows rolled back.
        let left = db
            .run_read("SELECT COUNT(*) AS n FROM plan_table")
            .await
            .unwrap();
        assert_eq!(left.rows, [json!({"N": 0})]);
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_explain_does_not_blame_plan_table_for_a_missing_table() {
        let db = live(&[]).await;
        let err = db
            .explain("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("ORA-00942"), "{message}");
        assert!(
            !message.contains("PLAN_TABLE appears unavailable"),
            "{message}"
        );
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_describe_gadgets_with_and_without_the_schema() {
        let db = live(&[]).await;
        let own = db.describe_table("gadgets", "").await.unwrap();
        let names: Vec<&str> = own.0.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "columns",
                "constraints",
                "foreign_keys",
                "referenced_by",
                "indexes",
                "checks",
                "table"
            ]
        );
        let columns: Vec<&Value> = own.0[0].1.rows.iter().map(|r| &r["COLUMN_NAME"]).collect();
        assert_eq!(
            columns,
            [&json!("ID"), &json!("WIDGET_ID"), &json!("LABEL")]
        );
        let fk = &own.0[2].1.rows;
        assert_eq!(fk.len(), 1);
        assert_eq!(fk[0]["REF_TABLE"], json!("WIDGETS"));
        assert_eq!(fk[0]["FROM_SCHEMA"], json!("SMOKE"));
        assert!(
            own.0[4]
                .1
                .rows
                .iter()
                .any(|r| r["INDEX_NAME"] == json!("GADGETS_WIDGET_IDX")),
            "{:?}",
            own.0[4].1.rows
        );
        let owned = db.describe_table("gadgets", "smoke").await.unwrap();
        assert_eq!(pretty(&owned), pretty(&own));
        let widgets = db.describe_table("widgets", "").await.unwrap();
        assert_eq!(widgets.0[3].1.row_count, 1, "gadgets references widgets");
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_list_and_search_the_catalog() {
        let db = live(&[]).await;
        let schemas = db.list_schemas().await.unwrap();
        assert_eq!(schemas.rows[0]["SCHEMA_NAME"], "SMOKE");
        let edges = db.relationships().await.unwrap();
        assert!(edges.rows.iter().any(|r| r["FROM_SCHEMA"] == "SMOKE"
            && r["FROM_TABLE"] == "GADGETS"
            && r["COLUMN_NAME"] == "WIDGET_ID"
            && r["REF_SCHEMA"] == "SMOKE"
            && r["REF_TABLE"] == "WIDGETS"
            && r["REF_COLUMN"] == "ID"));
        let tables = db.list_tables("").await.unwrap();
        assert_eq!(tables.rows.len(), 2);
        for (row, name) in tables.rows.iter().zip(["GADGETS", "WIDGETS"]) {
            assert_eq!(row["TABLE_SCHEMA"], "SMOKE");
            assert_eq!(row["TABLE_NAME"], name);
            assert_eq!(row["TABLE_TYPE"], "BASE TABLE");
            assert!(row.get("ESTIMATED_ROWS").is_some());
            assert!(row.get("COMMENT").is_some());
        }
        assert_eq!(db.list_tables("smoke").await.unwrap().rows, tables.rows);
        let found = db.search_schema("wid", "column", "").await.unwrap();
        assert_eq!(found.0.len(), 1);
        assert_eq!(
            found.0[0].1.rows,
            [
                json!({"TABLE_SCHEMA": "SMOKE", "TABLE_NAME": "GADGETS", "COLUMN_NAME": "WIDGET_ID", "DATA_TYPE": "NUMBER"})
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_the_sid_form_reaches_the_listener() {
        // The container's CDB is the SID FREE; its root may refuse the
        // application user, which is still Oracle's answer, not a parse error.
        let dsn = live_dsn_at("/?SID=FREE");
        match OracleAdapter::open(cfg_with(&[]), &dsn).await {
            Ok(db) => assert!(db.probe().await.unwrap().contains("Oracle")),
            Err(err) => {
                let message = err.to_string();
                assert!(message.contains("ORA-"), "{message}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_the_call_timeout_fails_a_long_query_and_the_pool_still_serves() {
        let db = live(&[("DB_QUERY_TIMEOUT", "1s")]).await;
        let started = Instant::now();
        // About two minutes of counting. (A CONNECT BY of 10^8 levels fails
        // at once with ORA-30009 in the container's memory.)
        let sql = "SELECT COUNT(*) FROM (SELECT level FROM dual CONNECT BY level <= 10000) a, (SELECT level FROM dual CONNECT BY level <= 10000) b, (SELECT level FROM dual CONNECT BY level <= 100) c";
        let err = db.run_read(sql).await.unwrap_err();
        assert!(err.to_string().contains("call timeout"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_still_serves(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_row_cap_past_what_one_fetch_may_ask_for_still_reads() {
        for max_rows in ["2147483647", "4294967295", "18446744073709551615"] {
            let db = live(&[("DB_MAX_ROWS", max_rows)]).await;
            let read = db.run_read("SELECT 1 AS one FROM dual").await.unwrap();
            assert_eq!(read.rows, [json!({"ONE": 1})], "{max_rows}");
            let tables = db.list_tables("").await.unwrap();
            assert_eq!(tables.row_count, 2, "{max_rows}");
            db.describe_table("gadgets", "").await.unwrap();
            db.search_schema("wid", "", "").await.unwrap();
            db.explain("SELECT id FROM widgets").await.unwrap();
            db.close().await;
        }
    }

    /// A TCP relay to the live database that can close every connection it
    /// carries at once, as a database or network dropping them would.
    struct Relay {
        addr: std::net::SocketAddr,
        carried: Arc<Mutex<Vec<std::net::TcpStream>>>,
    }

    impl Relay {
        fn start(upstream: String) -> Relay {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let carried = Arc::new(Mutex::new(Vec::new()));
            let streams = carried.clone();
            std::thread::spawn(move || {
                for client in listener.incoming() {
                    let client = client.unwrap();
                    let server = std::net::TcpStream::connect(&upstream).unwrap();
                    streams.lock().unwrap().push(client.try_clone().unwrap());
                    let directions = [
                        (client.try_clone().unwrap(), server.try_clone().unwrap()),
                        (server, client),
                    ];
                    for (mut from, mut to) in directions {
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            let _ = to.shutdown(std::net::Shutdown::Both);
                        });
                    }
                }
            });
            Relay { addr, carried }
        }

        fn drop_connections(&self) {
            for stream in self.carried.lock().unwrap().drain(..) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_pooled_connection_dropped_while_idle_is_replaced() {
        let dsn = live_dsn();
        let host_start = dsn.rfind('@').unwrap() + 1;
        let host_end = dsn[host_start..]
            .find('/')
            .map_or(dsn.len(), |i| host_start + i);
        let relay = Relay::start(dsn[host_start..host_end].to_owned());
        let relayed = format!("{}{}{}", &dsn[..host_start], relay.addr, &dsn[host_end..]);
        let db = OracleAdapter::open(cfg_with(&[]), &relayed).await.unwrap();
        assert_still_serves(&db).await;
        // The pool's idle connection is closed under it, well within a
        // minute of its last use; the next call is not the one to find out.
        relay.drop_connections();
        assert_still_serves(&db).await;
        db.close().await;
    }

    #[test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    fn live_more_calls_at_once_than_the_pool_has_connections_all_finish() {
        // Each call holds its connection for a second, so the pool's five are
        // all busy while the other calls wait for one to come back.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let finished = runtime.block_on(async {
            let db = live(&[]).await;
            let calls = (0..3 * MAX_CONNECTIONS).map(|_| {
                db.with_connection(CancellationToken::new(), |conn, _| {
                    conn.execute("BEGIN DBMS_SESSION.SLEEP(1); END;", &[])
                        .map_err(oracle_error)?;
                    Ok(())
                })
            });
            let results = tokio::time::timeout(
                Duration::from_secs(60),
                futures_util::future::join_all(calls),
            )
            .await
            .ok()?;
            for result in results {
                result.unwrap();
            }
            assert_still_serves(&db).await;
            db.close().await;
            Some(())
        });
        // A call still waiting for a connection blocks one of the runtime's
        // threads for good; shutting down without waiting lets the test fail
        // instead of hanging.
        runtime.shutdown_background();
        assert!(
            finished.is_some(),
            "calls were still waiting for a connection after 60 s"
        );
    }
}
