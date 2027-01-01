//! Oracle through the oracledb crate in Thin mode, the port of the
//! TypeScript build's src/db/oracle.ts. Pure Rust, no Oracle Instant Client,
//! as node-oracledb's Thin mode was pure JavaScript; connections go by host
//! and port with a service name or SID, and wallets and TNS aliases are not
//! supported, as before.
//!
//! The crate's API is synchronous, so every call into it runs on tokio's
//! blocking pool. A read fetches at most one row past the row cap, as
//! node-oracledb's maxRows did, so the cap bounds the fetch itself; the
//! query timeout is the connection's call timeout, as callTimeout was.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use oracledb::{
    Connection, FromDbValue, JsonValue, OracleNumber, OracleTimestamp, Pool, PoolConfig, Row,
    ToDbValue,
};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::config::ResolvedConfig;
use crate::db::normalize::{Cell, raw_json};
use crate::db::oracle_values::{
    OracleKind, connect_hint, explain_hint, is_verifier_unsupported, kind_of, local_date_cell,
    number_cell, parse_float_cell, unique_column_names, utc_date_cell,
};
use crate::db::rows::{RawRow, RowCollector, affected_result};
use crate::db::{DbAdapter, QueryResult, SectionResult};
use crate::drivers::SqlDriver;
use crate::dsn::{DsnParts, oracle_connect_string, parse_dsn};
use crate::errors::error_message;
use crate::json::{JsObject, js_number};

/// oracle.ts's pool: no connection opened up front (poolMin 0), at most 5.
/// Its 300-second idle timeout (poolTimeout) has no counterpart in the
/// crate's PoolConfig, so idle connections stay open until the pool closes.
const MIN_CONNECTIONS: usize = 0;
const MAX_CONNECTIONS: usize = 5;

/// How long a pooled connection may sit idle before it is pinged on reuse:
/// no time at all. node-oracledb saw on its socket at once when the
/// database or the network closed an idle connection, and replaced it; the
/// crate only finds out by using it. With poolPingInterval's 60 seconds the
/// first call within a minute of such a drop failed on the dead connection,
/// so every reuse pings instead, at the cost of one round trip per call.
const PING_INTERVAL: Duration = Duration::ZERO;

/// The most rows one fetch may ask Oracle for: more fails with ORA-01063
/// (fetch row count exceeds MINSWORDMAXVAL).
const MAX_FETCH_ROWS: u32 = i32::MAX as u32;

/// Oracle's listener port, where a DSN that names no port connects.
const DEFAULT_PORT: u16 = 1521;

/// The connect string the pool opens connections with. A DSN without a port
/// parses to port 0, which node-oracledb read as its default, 1521; the
/// crate would try port 0 itself, so the default is filled in here.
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
    /// One permit per connection the pool may open, held by a call from
    /// before it asks the pool for a connection until it has handed it back,
    /// so calls beyond five wait here, as node-oracledb queued them. The
    /// crate's pool must never have more callers than connections: it gives
    /// a connection handed back to a waiting caller only if it needs no
    /// ping, and one that does (every reuse, with [`PING_INTERVAL`] zero) is
    /// queued for the pool's manager thread without waking it, so the caller
    /// would wait until some later call came along. With a permit each, a
    /// caller only waits while the pool opens or pings a connection, and
    /// that finishing serves it.
    connection_slots: Arc<Semaphore>,
}

impl OracleAdapter {
    /// Creates the pool. No connection is opened, as oracle.ts's poolMin 0
    /// opened none, so the credentials are first tried by the first call.
    pub async fn open(cfg: ResolvedConfig, dsn: &str) -> Result<Self> {
        let parts = parse_dsn(SqlDriver::Oracle, dsn)?;
        let connect_string = connect_string(&parts);
        let pool = blocking(move || {
            let config = PoolConfig::default()
                .set_credentials(&parts.user, &parts.password)
                .set_connect_string(&connect_string)
                .map_err(connect_error)?
                .set_min_connections(MIN_CONNECTIONS)
                .set_max_connections(MAX_CONNECTIONS)
                .set_ping_interval(Some(PING_INTERVAL));
            oracledb::create_pool(config).map_err(connect_error)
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
    /// on it, once a connection slot is free. Opening a connection fails
    /// with oracleConnectHint's explanations, which oracle.ts only applied
    /// when creating the pool, where with poolMin 0 they could not fire.
    ///
    /// Handing the connection back rolls back a transaction left open (the
    /// rows EXPLAIN PLAN wrote, the locks of a SELECT ... FOR UPDATE), as
    /// node-oracledb's release did: the crate ends the request that way.
    async fn with_connection<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let pool = self.pool()?;
        let timeout = self.cfg.timeout;
        let slot = self
            .connection_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| anyhow!("{err}"))?;
        blocking(move || {
            let mut conn = pool.acquire().map_err(connect_error)?;
            let result = conn
                .set_call_timeout(Some(timeout))
                .map_err(oracle_error)
                .and_then(|()| work(&conn));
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

    /// Runs a query on a connection of its own, its rows under the caps.
    async fn query_rows(&self, sql: String, params: Vec<String>) -> Result<QueryResult> {
        let mut collector = RowCollector::new(&self.cfg);
        self.with_connection(move |conn| {
            read_rows(conn, &sql, &params, &mut collector)?;
            Ok(collector.finish())
        })
        .await
    }

    /// Runs catalog queries in order, each result under its key; a failing
    /// one fails the whole call, prefixed with its key.
    async fn sections(&self, sections: Vec<CatalogSection>) -> Result<SectionResult> {
        let mut out = Vec::with_capacity(sections.len());
        for s in sections {
            match self.query_rows(s.q, s.args).await {
                Ok(result) => out.push((s.key.to_owned(), result)),
                Err(err) => bail!("{}: {}", s.key, error_message(&err)),
            }
        }
        Ok(SectionResult(out))
    }
}

#[async_trait::async_trait]
impl DbAdapter for OracleAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn run_read(&self, sql: &str) -> Result<QueryResult> {
        self.query_rows(sql.to_owned(), Vec::new()).await
    }

    /// The statement, then a commit, as oracle.ts's autoCommit: each write
    /// commits on its own connection; separate calls never share a
    /// transaction.
    async fn run_write(&self, sql: &str) -> Result<QueryResult> {
        let sql = sql.to_owned();
        self.with_connection(move |conn| {
            let mut statement = conn
                .statement(&sql)
                .and_then(|builder| builder.build())
                .map_err(oracle_error)?;
            let executed = statement.execute(&[]).map_err(oracle_error)?;
            conn.commit().map_err(oracle_error)?;
            Ok(affected_result(rows_affected(
                statement.is_query(),
                statement.is_plsql(),
                executed.rows_affected(),
            )))
        })
        .await
    }

    async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
        let (q, args) = list_tables_query(schema);
        self.query_rows(q.to_owned(), args).await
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
        let explain = format!("EXPLAIN PLAN FOR {sql}");
        let mut collector = RowCollector::new(&self.cfg);
        self.with_connection(move |conn| {
            let planned = conn
                .execute(&explain, &[])
                .map_err(oracle_error)
                .and_then(|_| read_rows(conn, PLAN_SQL, &[], &mut collector));
            match planned {
                Ok(()) => Ok(collector.finish()),
                Err(err) => Err(anyhow!(explain_hint(&error_message(&err)))),
            }
        })
        .await
    }

    async fn probe(&self) -> Result<String> {
        self.with_connection(|conn| {
            if let Some(banner) = version_banner(conn) {
                return Ok(banner);
            }
            conn.query("SELECT 1 FROM DUAL", &[])
                .map_err(oracle_error)?;
            Ok("oracle (version not readable by this user)".to_owned())
        })
        .await
    }

    /// Closes the pool once no call is using it: now, or when the last call
    /// still running ends. oracle.ts closed it at once (`close(0)`); the
    /// crate cannot close a pool whose connections are busy.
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

/// Runs a query and reads its rows into the collector until a cap is hit.
/// At most one row past the row cap is fetched, in one round trip when the
/// cap allows, as node-oracledb's maxRows fetched.
fn read_rows(
    conn: &Connection,
    sql: &str,
    params: &[String],
    collector: &mut RowCollector,
) -> Result<()> {
    let batch = fetch_rows(collector.read_size());
    let binds: Vec<&dyn ToDbValue> = params.iter().map(|p| p as &dyn ToDbValue).collect();
    let cursor = conn
        .statement(sql)
        .and_then(|builder| builder.fetch_array_size(batch).prefetch_rows(batch).build())
        .and_then(|statement| statement.query(&binds))
        .map_err(oracle_error)?;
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
    for row in cursor {
        let row = row.map_err(oracle_error)?;
        let mut cells = Vec::with_capacity(names.len());
        for (index, (name, kind)) in names.iter().zip(&kinds).enumerate() {
            cells.push((name.clone(), cell(&row, index, kind).map_err(oracle_error)?));
        }
        if !collector.add(&RawRow::last_wins(cells)) {
            break;
        }
    }
    Ok(())
}

/// Rows asked for per fetch: the read size, so a capped read takes one round
/// trip, but at most [`MAX_FETCH_ROWS`], so a cap of i32::MAX or more (an
/// "unlimited" DB_MAX_ROWS) reads in fetches Oracle accepts.
fn fetch_rows(read_size: usize) -> u32 {
    u32::try_from(read_size).map_or(MAX_FETCH_ROWS, |n| n.min(MAX_FETCH_ROWS))
}

/// A column value as node-oracledb read it, by the column's kind; NULL is
/// [`Cell::Null`] whatever the type.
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
        OracleKind::LocalDate => read(row, index, local_cell),
        OracleKind::UtcDate => read(row, index, |t: OracleTimestamp| {
            if t.is_utc() {
                utc_cell(t)
            } else {
                local_cell(t)
            }
        }),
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

/// A DATE or TIMESTAMP, read in local time.
fn local_cell(t: OracleTimestamp) -> Cell {
    local_date_cell(
        t.year().into(),
        t.month().into(),
        t.day().into(),
        t.hour().into(),
        t.minute().into(),
        t.second().into(),
        t.nanoseconds(),
    )
}

/// A TIMESTAMP WITH (LOCAL) TIME ZONE, whose fields are in UTC.
fn utc_cell(t: OracleTimestamp) -> Cell {
    utc_date_cell(
        t.year().into(),
        t.month().into(),
        t.day().into(),
        t.hour().into(),
        t.minute().into(),
        t.second().into(),
        t.nanoseconds(),
    )
}

/// A JSON column's value as node-oracledb decoded it from OSON. A string,
/// binary or date at the top is the JS string, Buffer or Date that
/// normalize then capped or converted; anything else is already JSON.
fn json_cell(value: JsonValue) -> Cell {
    match value {
        JsonValue::String(s) => Cell::Text(s),
        JsonValue::Raw(bytes) => Cell::Bytes(bytes),
        JsonValue::Timestamp(t) => local_cell(t),
        other => Cell::Json(json_value(other)),
    }
}

/// What JSON.stringify wrote of the JavaScript value node-oracledb decoded
/// from OSON: numbers through parseFloat, dates as local Dates, binary as a
/// Buffer, a JSON id as its hex (JsonId's toJSON). Intervals and vectors
/// become a placeholder. node-oracledb kept an object's fields in their
/// stored order, which the crate's hash map loses, so they come in name
/// order instead (array-index names first, as JavaScript orders them).
fn json_value(value: JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Boolean(b) => Value::Bool(b),
        // JSON documents keep JavaScript numbers, as Postgres json/jsonb do;
        // only NUMBER columns keep exact text.
        JsonValue::Number(n) => raw_json(&parse_float_cell(&n.to_string())),
        JsonValue::BinaryFloat(x) => js_number(x.into()),
        JsonValue::BinaryDouble(x) => js_number(x),
        JsonValue::String(s) => Value::String(s),
        JsonValue::Timestamp(t) => raw_json(&local_cell(t)),
        JsonValue::Raw(bytes) => raw_json(&Cell::Bytes(bytes)),
        JsonValue::JsonId(bytes) => {
            Value::String(bytes.iter().map(|b| format!("{b:02x}")).collect())
        }
        JsonValue::JsonArray(items) => Value::Array(items.into_iter().map(json_value).collect()),
        JsonValue::JsonObject(fields) => {
            let mut fields: Vec<(String, JsonValue)> = fields.into_iter().collect();
            fields.sort_by(|(a, _), (b, _)| a.cmp(b));
            let mut object = JsObject::default();
            for (name, value) in fields {
                object.set(&name, json_value(value));
            }
            object.into_value()
        }
        JsonValue::IntervalDS(_) => raw_json(&unsupported(oracledb::DB_TYPE_INTERVAL_DS.name())),
        JsonValue::IntervalYM(_) => raw_json(&unsupported(oracledb::DB_TYPE_INTERVAL_YM.name())),
        JsonValue::Vector(_) => raw_json(&unsupported(oracledb::DB_TYPE_VECTOR.name())),
    }
}

/// node-oracledb's rowsAffected for a statement run without a result set:
/// none for a query (its rows went unread), only a non-zero count for
/// PL/SQL, and the count, 0 included, for anything else.
fn rows_affected(is_query: bool, is_plsql: bool, count: u64) -> Option<u64> {
    if is_query || (is_plsql && count == 0) {
        None
    } else {
        Some(count)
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

/// A failure to set up the pool or open a connection, with
/// oracleConnectHint's explanations.
fn connect_error(err: oracledb::Error) -> anyhow::Error {
    anyhow!(connect_hint(
        &oracle_message(&err),
        is_verifier_unsupported(&err)
    ))
}

// --- catalog SQL, as oracle.ts wrote it -------------------------------------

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

/// all_objects/user_objects covers tables and views in one query.
/// Materialised views are deliberately excluded.
fn list_tables_query(schema: &str) -> (&'static str, Vec<String>) {
    if !schema.is_empty() {
        return (
            "SELECT owner AS table_schema, object_name AS table_name, CASE object_type WHEN 'TABLE' THEN 'BASE TABLE' ELSE 'VIEW' END AS table_type FROM all_objects WHERE object_type IN ('TABLE', 'VIEW') AND owner = :1 ORDER BY object_name",
            vec![schema.to_uppercase()],
        );
    }
    (
        "SELECT USER AS table_schema, object_name AS table_name, CASE object_type WHEN 'TABLE' THEN 'BASE TABLE' ELSE 'VIEW' END AS table_type FROM user_objects WHERE object_type IN ('TABLE', 'VIEW') ORDER BY object_name",
        Vec::new(),
    )
}

fn oracle_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let owner = schema.to_uppercase();
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        secs.push(if !schema.is_empty() {
            section(
                "tables",
                "SELECT owner AS table_schema, object_name AS table_name, CASE object_type WHEN 'TABLE' THEN 'BASE TABLE' ELSE 'VIEW' END AS table_type FROM all_objects WHERE object_type IN ('TABLE', 'VIEW') AND LOWER(object_name) LIKE '%' || LOWER(:1) || '%' AND owner = :2 ORDER BY owner, object_name",
                &[pattern, &owner],
            )
        } else {
            section(
                "tables",
                "SELECT USER AS table_schema, object_name AS table_name, CASE object_type WHEN 'TABLE' THEN 'BASE TABLE' ELSE 'VIEW' END AS table_type FROM user_objects WHERE object_type IN ('TABLE', 'VIEW') AND LOWER(object_name) LIKE '%' || LOWER(:1) || '%' ORDER BY object_name",
                &[pattern],
            )
        });
    }
    if kind.is_empty() || kind == "column" {
        secs.push(if !schema.is_empty() {
            section(
                "columns",
                "SELECT owner AS table_schema, table_name, column_name, data_type FROM all_tab_columns WHERE LOWER(column_name) LIKE '%' || LOWER(:1) || '%' AND owner = :2 ORDER BY owner, table_name, column_id",
                &[pattern, &owner],
            )
        } else {
            section(
                "columns",
                "SELECT USER AS table_schema, table_name, column_name, data_type FROM user_tab_columns WHERE LOWER(column_name) LIKE '%' || LOWER(:1) || '%' ORDER BY table_name, column_id",
                &[pattern],
            )
        });
    }
    secs
}

/// Expects table and schema already upper-cased. With no schema it uses the
/// user_* views (the current user's objects), matching the list_tables
/// convention; the referenced side of FK joins always uses all_* because a
/// referenced constraint can belong to another owner.
fn oracle_describe(table: &str, schema: &str) -> Vec<CatalogSection> {
    if !schema.is_empty() {
        let args = [table, schema];
        return vec![
            section(
                "columns",
                "SELECT column_name, data_type, nullable, data_length, data_precision, data_scale, data_default FROM all_tab_columns WHERE table_name = :1 AND owner = :2 ORDER BY column_id",
                &args,
            ),
            section(
                "constraints",
                "SELECT ac.constraint_name, ac.constraint_type, acc.column_name, acc.position FROM all_constraints ac JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name WHERE ac.table_name = :1 AND ac.constraint_type IN ('P', 'U') AND ac.owner = :2 ORDER BY ac.constraint_name, acc.position",
                &args,
            ),
            section(
                "foreign_keys",
                "SELECT ac.constraint_name, ac.owner AS from_schema, ac.table_name AS from_table, acc.column_name, rc.owner AS ref_schema, rc.table_name AS ref_table, rcc.column_name AS ref_column FROM all_constraints ac JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name JOIN all_constraints rc ON rc.owner = ac.r_owner AND rc.constraint_name = ac.r_constraint_name JOIN all_cons_columns rcc ON rcc.owner = rc.owner AND rcc.constraint_name = rc.constraint_name AND rcc.position = acc.position WHERE ac.constraint_type = 'R' AND ac.table_name = :1 AND ac.owner = :2 ORDER BY ac.constraint_name, acc.position",
                &args,
            ),
            section(
                "referenced_by",
                "SELECT ac.constraint_name, ac.owner AS from_schema, ac.table_name AS from_table, acc.column_name, rcc.column_name AS ref_column FROM all_constraints rc JOIN all_constraints ac ON ac.r_owner = rc.owner AND ac.r_constraint_name = rc.constraint_name AND ac.constraint_type = 'R' JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name JOIN all_cons_columns rcc ON rcc.owner = rc.owner AND rcc.constraint_name = rc.constraint_name AND rcc.position = acc.position WHERE rc.table_name = :1 AND rc.owner = :2 ORDER BY ac.owner, ac.constraint_name, acc.position",
                &args,
            ),
            section(
                "indexes",
                "SELECT ai.index_name, ai.uniqueness, aic.column_name, aic.column_position FROM all_indexes ai JOIN all_ind_columns aic ON aic.index_owner = ai.owner AND aic.index_name = ai.index_name WHERE ai.table_name = :1 AND ai.table_owner = :2 ORDER BY ai.index_name, aic.column_position",
                &args,
            ),
        ];
    }

    let args = [table];
    vec![
        section(
            "columns",
            "SELECT column_name, data_type, nullable, data_length, data_precision, data_scale, data_default FROM all_tab_columns WHERE table_name = :1 ORDER BY column_id",
            &args,
        ),
        section(
            "constraints",
            "SELECT uc.constraint_name, uc.constraint_type, ucc.column_name, ucc.position FROM user_constraints uc JOIN user_cons_columns ucc ON ucc.constraint_name = uc.constraint_name WHERE uc.table_name = :1 AND uc.constraint_type IN ('P', 'U') ORDER BY uc.constraint_name, ucc.position",
            &args,
        ),
        section(
            "foreign_keys",
            "SELECT uc.constraint_name, USER AS from_schema, uc.table_name AS from_table, ucc.column_name, rc.owner AS ref_schema, rc.table_name AS ref_table, rcc.column_name AS ref_column FROM user_constraints uc JOIN user_cons_columns ucc ON ucc.constraint_name = uc.constraint_name JOIN all_constraints rc ON rc.owner = uc.r_owner AND rc.constraint_name = uc.r_constraint_name JOIN all_cons_columns rcc ON rcc.owner = rc.owner AND rcc.constraint_name = rc.constraint_name AND rcc.position = ucc.position WHERE uc.constraint_type = 'R' AND uc.table_name = :1 ORDER BY uc.constraint_name, ucc.position",
            &args,
        ),
        section(
            "referenced_by",
            "SELECT ac.constraint_name, ac.owner AS from_schema, ac.table_name AS from_table, acc.column_name, rcc.column_name AS ref_column FROM all_constraints rc JOIN all_constraints ac ON ac.r_owner = rc.owner AND ac.r_constraint_name = rc.constraint_name AND ac.constraint_type = 'R' JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name JOIN all_cons_columns rcc ON rcc.owner = rc.owner AND rcc.constraint_name = rc.constraint_name AND rcc.position = acc.position WHERE rc.table_name = :1 AND rc.owner = USER ORDER BY ac.owner, ac.constraint_name, acc.position",
            &args,
        ),
        section(
            "indexes",
            "SELECT ui.index_name, ui.uniqueness, uic.column_name, uic.column_position FROM user_indexes ui JOIN user_ind_columns uic ON uic.index_name = ui.index_name WHERE ui.table_name = :1 ORDER BY ui.index_name, uic.column_position",
            &args,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;
    use crate::config::load_config;
    use crate::db::normalize::normalize;
    use crate::json::stringify_pretty;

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
    fn list_tables_reads_the_users_objects_or_an_upper_cased_owners() {
        let (q, args) = list_tables_query("");
        assert!(q.contains(" FROM user_objects "), "{q}");
        assert!(args.is_empty());
        let (q, args) = list_tables_query("smoke");
        assert!(
            q.contains(" FROM all_objects ") && q.contains("owner = :1"),
            "{q}"
        );
        assert_eq!(args, ["SMOKE"]);
    }

    #[test]
    fn describe_runs_oracle_ts_sections_in_order() {
        let order = [
            "columns",
            "constraints",
            "foreign_keys",
            "referenced_by",
            "indexes",
        ];
        let own = oracle_describe("GADGETS", "");
        assert_eq!(keys(&own), order);
        assert!(own.iter().all(|s| s.args == ["GADGETS"]));
        assert!(own[1].q.contains(" FROM user_constraints "), "{}", own[1].q);
        assert!(own[4].q.contains(" FROM user_indexes "), "{}", own[4].q);
        assert!(own[3].q.contains("rc.owner = USER"), "{}", own[3].q);

        let owned = oracle_describe("GADGETS", "SMOKE");
        assert_eq!(keys(&owned), order);
        assert!(owned.iter().all(|s| s.args == ["GADGETS", "SMOKE"]));
        assert!(owned.iter().all(|s| !s.q.contains("user_")));
    }

    #[test]
    fn search_upper_cases_the_schema_but_not_the_pattern() {
        let both = oracle_search("Wid", "", "smoke");
        assert_eq!(keys(&both), ["tables", "columns"]);
        assert!(both.iter().all(|s| s.args == ["Wid", "SMOKE"]));
        assert!(both[0].q.contains(" FROM all_objects "), "{}", both[0].q);
        assert!(
            both[1].q.contains(" FROM all_tab_columns "),
            "{}",
            both[1].q
        );

        let tables = oracle_search("Wid", "table", "");
        assert_eq!(keys(&tables), ["tables"]);
        assert_eq!(tables[0].args, ["Wid"]);
        assert!(
            tables[0].q.contains(" FROM user_objects "),
            "{}",
            tables[0].q
        );

        let columns = oracle_search("Wid", "column", "");
        assert_eq!(keys(&columns), ["columns"]);
        assert!(
            columns[0].q.contains(" FROM user_tab_columns "),
            "{}",
            columns[0].q
        );

        assert!(oracle_search("Wid", "view", "").is_empty());
    }

    #[test]
    fn a_fetch_asks_for_the_read_size_but_never_more_than_oracle_accepts() {
        let read_size =
            |max_rows: &str| RowCollector::new(&cfg_with(&[("DB_MAX_ROWS", max_rows)])).read_size();
        assert_eq!(fetch_rows(read_size("500")), 501);
        assert_eq!(fetch_rows(read_size("2147483646")), 2_147_483_647);
        for max_rows in [
            "2147483647",
            "3000000000",
            "4294967295",
            "5000000000",
            "18446744073709551615",
        ] {
            assert_eq!(fetch_rows(read_size(max_rows)), 2_147_483_647, "{max_rows}");
        }
    }

    #[test]
    fn rows_affected_is_node_oracledbs() {
        assert_eq!(rows_affected(false, false, 3), Some(3));
        // DDL reports 0 rows.
        assert_eq!(rows_affected(false, false, 0), Some(0));
        assert_eq!(rows_affected(false, true, 0), None);
        assert_eq!(rows_affected(false, true, 1), Some(1));
        assert_eq!(rows_affected(true, false, 5), None);
    }

    fn number(text: &str) -> JsonValue {
        JsonValue::Number(text.parse().unwrap())
    }

    #[test]
    fn json_object_fields_come_in_name_order_array_indexes_first() {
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
            "{\n  \"2\": 5,\n  \"10\": 4,\n  \"a\": 2,\n  \"b\": 1,\n  \"name\": 6,\n  \"zz\": 3\n}"
        );
    }

    #[test]
    fn json_values_are_what_json_stringify_wrote_of_node_oracledbs() {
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
        let date = raw_json(&local_date_cell(2026, 7, 29, 12, 34, 56, 789_123_456));
        assert_eq!(
            json_value(value),
            json!([
                null,
                true,
                1.5,
                12345678901234567000.0,
                1.100000023841858,
                2.25,
                "s",
                {"type": "Buffer", "data": [104, 105]},
                "ab01",
                date,
                "<unsupported type DB_TYPE_INTERVAL_YM>"
            ])
        );
    }

    #[test]
    fn a_json_document_number_past_15_digits_stays_a_json_number() {
        assert_eq!(
            json_value(number("9007199254740993")),
            json!(9_007_199_254_740_992u64)
        );
        assert_eq!(
            json_cell(number("12345678901234567890")),
            Cell::Json(json!(12_345_678_901_234_567_000.0))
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
        assert_eq!(json_cell(JsonValue::Timestamp(t)), local_cell(t));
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
    async fn open_creates_the_pool_without_connecting_and_close_ends_it() {
        // Nothing listens on port 1, and no connection is attempted.
        let db = OracleAdapter::open(cfg_with(&[]), "oracle://u:p@127.0.0.1:1/svc")
            .await
            .unwrap();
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

    /// The TypeScript build's output for this read on the R-ORA table.
    const WIDGETS_JSON: &str = "{\n  \"columns\": [\n    \"ID\",\n    \"NAME\"\n  ],\n  \"rows\": [\n    {\n      \"ID\": 1,\n      \"NAME\": \"one\"\n    },\n    {\n      \"ID\": 2,\n      \"NAME\": \"two\"\n    }\n  ],\n  \"row_count\": 2\n}";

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
    async fn live_open_does_not_authenticate_and_a_call_reports_the_login_error() {
        let dsn = live_dsn().replacen(":smoke@", ":wrong@", 1);
        let db = OracleAdapter::open(cfg_with(&[]), &dsn).await.unwrap();
        let message = db.probe().await.unwrap_err().to_string();
        assert!(message.contains("ORA-01017"), "{message}");
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_a_call_fails_when_nothing_listens() {
        let db = OracleAdapter::open(cfg_with(&[]), "oracle://u:p@127.0.0.1:1/svc")
            .await
            .unwrap();
        let message = db.probe().await.unwrap_err().to_string();
        assert!(message.contains("refused"), "{message}");
    }

    #[tokio::test]
    #[ignore = "needs Oracle: DB_MCP_TEST_ORACLE_DSN"]
    async fn live_run_read_matches_the_typescript_build() {
        let db = live(&[]).await;
        // Rows 1 and 2 only: another test inserts and deletes row 98.
        let result = db
            .run_read("SELECT id, name FROM widgets WHERE id <= 2 ORDER BY id")
            .await
            .unwrap();
        assert_eq!(pretty(&result), WIDGETS_JSON);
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
            .run_write("INSERT INTO widgets (id, name) VALUES (98, 'live')")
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
        let plan = db.explain("SELECT id FROM widgets").await.unwrap();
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
    async fn live_explain_hints_at_plan_table_on_ora_00942() {
        let db = live(&[]).await;
        let err = db
            .explain("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("ORA-00942"), "{message}");
        assert!(
            message.ends_with(" (PLAN_TABLE appears unavailable for this user; a DBA can create it via $ORACLE_HOME/rdbms/admin/utlxplan.sql)"),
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
                "indexes"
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
        let tables = db.list_tables("").await.unwrap();
        assert_eq!(
            tables.rows,
            [
                json!({"TABLE_SCHEMA": "SMOKE", "TABLE_NAME": "GADGETS", "TABLE_TYPE": "BASE TABLE"}),
                json!({"TABLE_SCHEMA": "SMOKE", "TABLE_NAME": "WIDGETS", "TABLE_TYPE": "BASE TABLE"}),
            ]
        );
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
        let db = OracleAdapter::open(cfg_with(&[]), &dsn).await.unwrap();
        match db.probe().await {
            Ok(version) => assert!(version.contains("Oracle"), "{version}"),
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
            let calls =
                (0..3 * MAX_CONNECTIONS).map(|_| db.run_write("BEGIN DBMS_SESSION.SLEEP(1); END;"));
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
