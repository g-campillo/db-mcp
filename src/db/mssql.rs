//! SQL Server through tiberius, the port of the TypeScript build's
//! src/db/mssql.ts. A read streams its rows and the request is cancelled (a
//! TDS Attention) the moment a cap is reached, so the row limit bounds what
//! is fetched rather than only what is returned. Values are converted as
//! tedious 20 converted them under node-mssql's defaults (useUTC), and a
//! request that sees no response within the query timeout is cancelled on
//! the server, as tedious's requestTimeout cancelled it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::DateTime as UtcDateTime;
use futures_util::TryStreamExt;
use serde_json::Value;
use tiberius::{
    AuthMethod, Client, ColumnData, Config, EncryptionLevel, QueryItem, QueryStream, SqlBrowser,
    ToSql,
};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::config::ResolvedConfig;
use crate::db::normalize::{Cell, MAX_NUMBER_DIGITS, significant_digits};
use crate::db::pool::{Pool, Pooled};
use crate::db::rows::{RawRow, RowCollector, affected_result};
use crate::db::{DbAdapter, QueryResult, SectionResult};
use crate::drivers::SqlDriver;
use crate::dsn::{DsnParts, parse_dsn};
use crate::errors::error_message;
use crate::js::js_trim;
use crate::json::js_key_order;

/// node-mssql's pool settings: at most 5 connections, idle ones closed after
/// 5 minutes, 10 seconds to connect.
const MAX_CONNECTIONS: usize = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long tedious waited for the server to acknowledge a cancel
/// (its cancelTimeout) before giving the connection up.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PORT: u16 = 1433;
/// The application name node-mssql logged in with when the DSN gave none,
/// kept so APP_NAME() and server-side session filters see what they saw.
const DEFAULT_APP_NAME: &str = "node-mssql";

/// The session options tedious set on every connection after login, with
/// node-mssql's configuration. They decide results (ANSI_WARNINGS,
/// CONCAT_NULL_YIELDS_NULL, the date format) and plans (ARITHABORT).
const INITIAL_SQL: &str = "set ansi_nulls on
set ansi_null_dflt_on on
set ansi_padding on
set ansi_warnings on
set arithabort on
set concat_null_yields_null on
set datefirst 7
set dateformat mdy
set implicit_transactions off
set language us_english
set numeric_roundabort off
set quoted_identifier on
set textsize 2147483647
set transaction isolation level read committed
set xact_abort off";

/// The single column SQL Server splits a FOR JSON / FOR XML result into;
/// node-mssql joined its rows back into one.
const JSON_COLUMN_ID: &str = "JSON_F52E2B61-18A1-11d1-B105-00805F49916B";
const XML_COLUMN_ID: &str = "XML_F52E2B61-18A1-11d1-B105-00805F49916B";

type MssqlClient = Client<OneFlight<Compat<TcpStream>>>;

/// The connection settings mssqlConfig took from a parsed DSN, less the
/// credentials, which go straight from the DSN into the login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MssqlSettings {
    pub host: String,
    /// The port, 1433 when the DSN names none; None when an instance name
    /// is resolved through SQL Browser (node-mssql dropped the port then).
    pub port: Option<u16>,
    /// None when the DSN names none, for the login's default database.
    pub database: Option<String>,
    pub encrypt: bool,
    pub trust_server_certificate: bool,
    pub instance_name: Option<String>,
    pub app_name: String,
}

impl MssqlSettings {
    /// How the connection uses TLS: the encryption level, and whether the
    /// server certificate is accepted without validation. tedious did not
    /// validate the certificate of a login-only encryption; tiberius would.
    pub fn encryption(&self) -> (EncryptionLevel, bool) {
        if self.encrypt {
            (EncryptionLevel::Required, self.trust_server_certificate)
        } else {
            (EncryptionLevel::Off, true)
        }
    }

    /// The server as tedious named it in its connect timeout message.
    pub fn target(&self) -> String {
        match (&self.instance_name, self.port) {
            (Some(instance), None) => format!("{}\\{instance}", self.host),
            (_, port) => format!("{}:{}", self.host, port.unwrap_or(DEFAULT_PORT)),
        }
    }
}

/// mssqlConfig: host, port (1433 by default), database, and the
/// encrypt, trustservercertificate, instance (or instancename) and app name
/// (or appname) query options.
pub fn mssql_settings(parts: &DsnParts) -> MssqlSettings {
    let given = |k: &str| parts.options.get(k).map(String::as_str);
    // mssql took the first option that was present, even empty, once either
    // was non-empty; an empty instance or app name then counted as none.
    let first_of = |a: &str, b: &str| {
        let truthy = |k: &str| given(k).is_some_and(|v| !v.is_empty());
        (truthy(a) || truthy(b))
            .then(|| given(a).or(given(b)).unwrap_or_default().to_owned())
            .filter(|v| !v.is_empty())
    };
    let instance_name = first_of("instance", "instancename");
    MssqlSettings {
        host: parts.host.clone(),
        port: instance_name.is_none().then_some(if parts.port == 0 {
            DEFAULT_PORT
        } else {
            parts.port
        }),
        database: (!parts.database.is_empty()).then(|| parts.database.clone()),
        encrypt: option_bool(given("encrypt"), false),
        trust_server_certificate: option_bool(given("trustservercertificate"), false),
        instance_name,
        app_name: first_of("app name", "appname").unwrap_or_else(|| DEFAULT_APP_NAME.to_owned()),
    }
}

/// mssqlConfig's bool: disable, false, 0 and no are false; true, 1, yes and
/// strict are true; anything else is false; absent is the fallback.
fn option_bool(value: Option<&str>, fallback: bool) -> bool {
    match value.map(str::to_lowercase).as_deref() {
        None => fallback,
        Some("true" | "1" | "yes" | "strict") => true,
        Some(_) => false,
    }
}

/// The tiberius config for the settings and the DSN's credentials.
fn tiberius_config(settings: &MssqlSettings, parts: &DsnParts) -> Config {
    let mut config = Config::new();
    config.host(&settings.host);
    if let Some(port) = settings.port {
        config.port(port);
    }
    if let Some(database) = &settings.database {
        config.database(database);
    }
    if let Some(instance) = &settings.instance_name {
        config.instance_name(instance);
    }
    config.application_name(&settings.app_name);
    config.authentication(AuthMethod::sql_server(&parts.user, &parts.password));
    let (level, trust_cert) = settings.encryption();
    config.encryption(level);
    if trust_cert {
        config.trust_cert();
    }
    // The query timeout is db-mcp's own (see `timed`), as tedious's was: a
    // tiberius command timeout would abandon the connection instead of
    // cancelling the request on the server.
    config.command_timeout(None);
    // tedious decoded malformed UTF-16 instead of failing the read.
    config.lossy_utf16_decoding(true);
    config
}

/// A pooled connection.
struct Connection {
    client: MssqlClient,
    /// Set once the connection has been handed out. A connection handed out
    /// again is checked first, as node-mssql's pool ran SELECT 1 on it.
    handed_out: bool,
}

/// How a request ended, when it did not fail.
#[derive(Debug, PartialEq)]
enum Ended {
    /// The whole response was read.
    Complete,
    /// A cap was hit and the rest of the response is unwanted.
    Stopped,
}

/// How a request failed.
#[derive(Debug)]
enum Failed {
    /// No response within the request timeout.
    TimedOut,
    Driver(tiberius::error::Error),
}

/// The SQL Server [`DbAdapter`]: a pool of tiberius clients.
pub struct MssqlAdapter {
    cfg: ResolvedConfig,
    settings: MssqlSettings,
    config: Config,
    pool: Pool<Connection>,
}

impl MssqlAdapter {
    /// Builds the pool and opens one connection (node-mssql's
    /// `pool.connect()`), so a bad DSN or an unreachable server fails here.
    pub async fn open(cfg: ResolvedConfig, dsn: &str) -> Result<Self> {
        let parts = parse_dsn(SqlDriver::SqlServer, dsn)?;
        let settings = mssql_settings(&parts);
        let config = tiberius_config(&settings, &parts);
        let adapter = MssqlAdapter {
            cfg,
            settings,
            config,
            pool: Pool::new(MAX_CONNECTIONS, IDLE_TIMEOUT),
        };
        adapter.client().await?.release();
        Ok(adapter)
    }

    /// A new connection: TCP (through SQL Browser for a named instance),
    /// login and tedious's session options, within tedious's connect timeout.
    async fn connect(&self) -> Result<MssqlClient> {
        let connecting = async {
            let tcp = TcpStream::connect_named(&self.config).await?;
            let mut client =
                Client::connect(self.config.clone(), OneFlight::new(tcp.compat_write())).await?;
            client
                .simple_query(INITIAL_SQL)
                .await?
                .into_results()
                .await?;
            Ok(client)
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(connected) => connected.map_err(mssql_error),
            Err(_) => bail!(
                "Failed to connect to {} in {}ms",
                self.settings.target(),
                CONNECT_TIMEOUT.as_millis()
            ),
        }
    }

    /// A pooled connection, opened if none is idle. An idle one that no
    /// longer answers is closed and the next one tried.
    async fn client(&self) -> Result<Pooled<'_, Connection>> {
        loop {
            let mut conn = self
                .pool
                .get(|| async {
                    Ok(Connection {
                        client: self.connect().await?,
                        handed_out: false,
                    })
                })
                .await?;
            let reused = std::mem::replace(&mut conn.handed_out, true);
            if !reused || self.still_works(&mut conn.client).await {
                return Ok(conn);
            }
        }
    }

    /// node-mssql's pool validation: SELECT 1, within the request timeout.
    async fn still_works(&self, client: &mut MssqlClient) -> bool {
        let check = async { client.simple_query("SELECT 1;").await?.into_results().await };
        timed(self.cfg.timeout, check).await.is_ok()
    }

    /// Hands a connection back after its request, or closes it when it can
    /// no longer be trusted, and turns a failure into the error to report.
    async fn settle(
        &self,
        mut conn: Pooled<'_, Connection>,
        ended: std::result::Result<Ended, Failed>,
    ) -> Result<()> {
        match ended {
            Ok(Ended::Complete) => {
                conn.release();
                Ok(())
            }
            Ok(Ended::Stopped) => {
                if cancel(&mut conn.client).await {
                    conn.release();
                }
                Ok(())
            }
            Err(Failed::TimedOut) => {
                if cancel(&mut conn.client).await {
                    conn.release();
                }
                Err(timeout_error(self.cfg.timeout))
            }
            Err(Failed::Driver(err)) => {
                // tiberius reports a server error only once the rest of its
                // response has been read, so the connection is still in step
                // with the server; anything else may have left it mid-message.
                if matches!(err, tiberius::error::Error::Server(_)) {
                    conn.release();
                }
                Err(mssql_error(err))
            }
        }
    }

    /// Streams a statement's result sets into the caps, as node-mssql's
    /// streaming request did: each result set's columns replace the last
    /// one's, rows accumulate across them.
    async fn query_rows(&self, sql: &str, params: &[&str]) -> Result<QueryResult> {
        let mut conn = self.client().await?;
        let mut collector = RowCollector::new(&self.cfg);
        let ended = read_rows(
            &mut conn.client,
            sql,
            params,
            self.cfg.timeout,
            &mut collector,
        )
        .await;
        self.settle(conn, ended).await?;
        Ok(collector.finish())
    }

    /// Runs catalog queries in order, each result under its key; a failing
    /// one fails the whole call, prefixed with its key.
    async fn sections(&self, sections: Vec<CatalogSection>) -> Result<SectionResult> {
        let mut out = Vec::with_capacity(sections.len());
        for s in sections {
            let args: Vec<&str> = s.args.iter().map(String::as_str).collect();
            match self.query_rows(&s.q, &args).await {
                Ok(result) => out.push((s.key.to_owned(), result)),
                Err(err) => bail!("{}: {}", s.key, error_message(&err)),
            }
        }
        Ok(SectionResult(out))
    }

    /// SHOWPLAN_ALL on a connection of its own, then the statement: the
    /// first result set is the plan.
    async fn explain_on(&self, client: &mut MssqlClient, sql: &str) -> Result<QueryResult> {
        // SET SHOWPLAN statements must be alone in their batch, and a plain
        // batch: through sp_executesql the plan mode would not apply and the
        // statement would run.
        let set_showplan = async {
            client
                .simple_query("SET SHOWPLAN_ALL ON")
                .await?
                .into_results()
                .await
        };
        timed(self.cfg.timeout, set_showplan)
            .await
            .map_err(|failed| self.failure(failed))?;

        let mut stream = start(client, sql, &[], self.cfg.timeout)
            .await
            .map_err(|failed| self.failure(failed))?;
        let mut collector = RowCollector::new(&self.cfg);
        let mut sets = ResultSets::default();
        // node-mssql's recordset: the first result set that has columns.
        let mut in_first = false;
        let mut seen_first = false;
        while let Some(item) = stream.try_next().await.map_err(mssql_error)? {
            let raw = match item {
                QueryItem::Metadata(meta) => {
                    if let Some(joined) = sets.finish()
                        && in_first
                        && !collector.done()
                    {
                        collector.add(&joined);
                    }
                    let columns = sets.start(column_names(&meta));
                    in_first = !seen_first && !columns.is_empty();
                    if in_first {
                        seen_first = true;
                        collector.set_columns(columns);
                    }
                    continue;
                }
                QueryItem::Row(row) => sets.row(row),
            };
            if let Some(raw) = raw
                && in_first
                && !collector.done()
            {
                collector.add(&raw);
            }
        }
        if let Some(joined) = sets.finish()
            && in_first
            && !collector.done()
        {
            collector.add(&joined);
        }
        Ok(collector.finish())
    }

    /// The error a failed request reports.
    fn failure(&self, failed: Failed) -> anyhow::Error {
        match failed {
            Failed::TimedOut => timeout_error(self.cfg.timeout),
            Failed::Driver(err) => mssql_error(err),
        }
    }
}

#[async_trait::async_trait]
impl DbAdapter for MssqlAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn run_read(&self, sql: &str) -> Result<QueryResult> {
        self.query_rows(sql, &[]).await
    }

    /// node-mssql's batch summed the row counts of the statement's DONE
    /// tokens. tiberius reports row counts only for an RPC, so the
    /// statement runs through sp_executesql; DML behaves the same there.
    async fn run_write(&self, sql: &str) -> Result<QueryResult> {
        let mut conn = self.client().await?;
        let executed = timed(self.cfg.timeout, conn.client.execute(sql, &[])).await;
        let rows_affected = executed
            .as_ref()
            .map(|result| result.rows_affected().iter().sum::<u64>())
            .ok();
        self.settle(conn, executed.map(|_| Ended::Complete)).await?;
        Ok(affected_result(rows_affected))
    }

    async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
        let (q, args) = list_tables_query(schema);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.query_rows(&q, &args).await
    }

    async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
        self.sections(ms_describe(table, schema)).await
    }

    async fn search_schema(
        &self,
        pattern: &str,
        kind: &str,
        schema: &str,
    ) -> Result<SectionResult> {
        self.sections(ms_search(pattern, kind, schema)).await
    }

    /// SHOWPLAN_ALL is sticky session state: a connection left in plan mode
    /// would hand plans instead of data to whoever borrows it next. So it
    /// runs on a connection of its own, closed whatever happens.
    async fn explain(&self, sql: &str) -> Result<QueryResult> {
        let mut client = self.connect().await?;
        let result = self.explain_on(&mut client, sql).await;
        let _ = tokio::time::timeout(CANCEL_TIMEOUT, client.close()).await;
        result
    }

    async fn probe(&self) -> Result<String> {
        let result = self.query_rows("SELECT @@VERSION AS version", &[]).await?;
        let version = match result.rows.first().and_then(|row| row.get("version")) {
            None | Some(Value::Null) => "sqlserver".to_owned(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        Ok(js_trim(version.split('\n').next().unwrap_or_default()).to_owned())
    }

    async fn close(&self) {
        self.pool.close();
    }
}

/// Runs a request under the query timeout, as tedious's requestTimeout,
/// which ran from sending the request to its first response.
async fn timed<T>(
    timeout: Duration,
    request: impl Future<Output = tiberius::Result<T>>,
) -> std::result::Result<T, Failed> {
    match tokio::time::timeout(timeout, request).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(Failed::Driver(err)),
        Err(_) => Err(Failed::TimedOut),
    }
}

/// Sends the statement: a plain T-SQL batch without parameters (node-mssql's
/// `batch`), sp_executesql with them (its `query`). Resolves once the first
/// result set (or the end of the response) has arrived.
async fn start<'a>(
    client: &'a mut MssqlClient,
    sql: &'a str,
    params: &'a [&'a str],
    timeout: Duration,
) -> std::result::Result<QueryStream<'a>, Failed> {
    let args: Vec<&dyn ToSql> = params.iter().map(|p| p as &dyn ToSql).collect();
    timed(timeout, async {
        if args.is_empty() {
            client.simple_query(sql).await
        } else {
            client.query(sql, &args).await
        }
    })
    .await
}

/// Reads a statement's result sets into the collector, stopping when a cap
/// is hit.
async fn read_rows(
    client: &mut MssqlClient,
    sql: &str,
    params: &[&str],
    timeout: Duration,
    collector: &mut RowCollector,
) -> std::result::Result<Ended, Failed> {
    let mut stream = start(client, sql, params, timeout).await?;
    let mut sets = ResultSets::default();
    while let Some(item) = stream.try_next().await.map_err(Failed::Driver)? {
        let raw = match item {
            QueryItem::Metadata(meta) => {
                // The previous result set ends: a FOR JSON result's joined
                // row is added under its own columns.
                let joined = sets.finish();
                if joined.is_some_and(|row| !collector.add(&row)) {
                    return Ok(Ended::Stopped);
                }
                collector.set_columns(sets.start(column_names(&meta)));
                continue;
            }
            QueryItem::Row(row) => sets.row(row),
        };
        if raw.is_some_and(|row| !collector.add(&row)) {
            return Ok(Ended::Stopped);
        }
    }
    if let Some(joined) = sets.finish() {
        collector.add(&joined);
    }
    Ok(Ended::Complete)
}

/// Sends a TDS Attention for the request in flight (node-mssql's
/// `request.cancel()`), which stops the work on the server, and waits for
/// the acknowledgement. False when the connection cannot be trusted
/// afterwards: tiberius 0.13 finds the acknowledgement only inside the
/// cancelled response's own message, and SQL Server usually ends that
/// message first and acknowledges in a message of its own, so a cancelled
/// connection is usually closed rather than reused.
async fn cancel(client: &mut MssqlClient) -> bool {
    matches!(
        tokio::time::timeout(CANCEL_TIMEOUT, client.cancel_query()).await,
        Ok(Ok(()))
    )
}

fn column_names(meta: &tiberius::ResultMetadata) -> Vec<String> {
    meta.columns().iter().map(|c| c.name().to_owned()).collect()
}

/// Turns a stream's result sets into rows as node-mssql built them.
#[derive(Debug, Default)]
struct ResultSets {
    /// The current result set's column names, in order, repeats included.
    names: Vec<String>,
    /// The text so far of a FOR JSON / FOR XML result.
    chunks: Option<String>,
}

impl ResultSets {
    /// A result set begins; returns the keys its rows are read by (one per
    /// name, array-index names first: mssql's `Object.keys(columns)`).
    fn start(&mut self, names: Vec<String>) -> Vec<String> {
        let chunked =
            matches!(names.as_slice(), [only] if only == JSON_COLUMN_ID || only == XML_COLUMN_ID);
        self.chunks = chunked.then(String::new);
        self.names = names;
        js_key_order(self.names.clone())
    }

    /// A row as mssql's row object, a repeated name collecting its values
    /// in an array; None while a FOR JSON / FOR XML result is being joined.
    fn row(&mut self, cells: impl IntoIterator<Item = ColumnData<'static>>) -> Option<RawRow> {
        let mut cells = cells.into_iter();
        if let Some(chunks) = &mut self.chunks {
            // Array.join writes a null chunk as "".
            if let Some(Cell::Text(chunk)) = cells.next().map(cell) {
                chunks.push_str(&chunk);
            }
            return None;
        }
        let pairs = self.names.iter().cloned().zip(cells.map(cell));
        Some(RawRow::merge_duplicates(pairs))
    }

    /// The result set ends: the joined row of a FOR JSON / FOR XML result.
    fn finish(&mut self) -> Option<RawRow> {
        let joined = self.chunks.take()?;
        let name = self.names.first()?.clone();
        Some(RawRow::merge_duplicates([(name, Cell::Text(joined))]))
    }
}

/// The message for a driver error: the server's own for a database error
/// (tedious's message, e.g. "Invalid object name 'no_such_widget'."),
/// otherwise tiberius's description.
fn mssql_error(err: tiberius::error::Error) -> anyhow::Error {
    match err {
        tiberius::error::Error::Server(token) => anyhow!("{}", token.message()),
        other => anyhow!("{other}"),
    }
}

/// tedious's request timeout error.
fn timeout_error(timeout: Duration) -> anyhow::Error {
    let ms = timeout.as_nanos() as f64 / 1e6;
    anyhow!(
        "Timeout: Request failed to complete in {}ms",
        ryu_js::Buffer::new().format(ms)
    )
}

// --- values ----------------------------------------------------------------

/// A column value as tedious 20 produced it under node-mssql's defaults.
pub fn cell(data: ColumnData<'_>) -> Cell {
    fn or_null<T>(value: Option<T>, convert: impl FnOnce(T) -> Cell) -> Cell {
        value.map_or(Cell::Null, convert)
    }
    match data {
        ColumnData::U8(v) => or_null(v, |x| Cell::Number(x.into())),
        ColumnData::I16(v) => or_null(v, |x| Cell::Number(x.into())),
        ColumnData::I32(v) => or_null(v, |x| Cell::Number(x.into())),
        // bigint as a string, as tedious read it.
        ColumnData::I64(v) => or_null(v, |x| Cell::Text(x.to_string())),
        // real as a float32: the exact widening.
        ColumnData::F32(v) => or_null(v, |x| Cell::Number(x.into())),
        // float, and money and smallmoney, which tiberius computes as
        // tedious did: the scaled integer as a double, divided by 10000.
        ColumnData::F64(v) => or_null(v, Cell::Number),
        ColumnData::Bit(v) => or_null(v, Cell::Bool),
        ColumnData::String(v) => or_null(v, |s| Cell::Text(s.into_owned())),
        ColumnData::Guid(v) => or_null(v, |g| Cell::Text(g.to_string().to_uppercase())),
        // CLR types (geography, geometry, hierarchyid) arrive as their bytes.
        ColumnData::Binary(v) => or_null(v, |b| Cell::Bytes(b.into_owned())),
        // decimal and numeric: the nearest double, or the exact text past 15
        // significant digits.
        ColumnData::Numeric(v) => or_null(v, |n| numeric_cell(n.value(), n.scale())),
        ColumnData::Xml(v) => or_null(v, |x| Cell::Text(x.into_owned().into_string())),
        ColumnData::DateTime(v) => or_null(v, |d| {
            let ms = js_round(f64::from(d.seconds_fragments()) * (3.0 + 1.0 / 3.0)) as i64;
            utc_millis((DAYS_TO_1900 + i64::from(d.days())) * MS_PER_DAY + ms)
        }),
        ColumnData::SmallDateTime(v) => or_null(v, |d| {
            let minutes = i64::from(d.seconds_fragments());
            utc_millis((DAYS_TO_1900 + i64::from(d.days())) * MS_PER_DAY + minutes * 60_000)
        }),
        ColumnData::Time(v) => or_null(v, |t| utc_millis(time_millis(t))),
        ColumnData::Date(v) => or_null(v, |d| utc_millis(date_millis(d))),
        ColumnData::DateTime2(v) => or_null(v, |d| {
            utc_millis(date_millis(d.date()) + time_millis(d.time()))
        }),
        // The stored value is UTC; the offset only says how it was written.
        ColumnData::DateTimeOffset(v) => or_null(v, |d| {
            let d = d.datetime2();
            utc_millis(date_millis(d.date()) + time_millis(d.time()))
        }),
    }
}

const MS_PER_DAY: i64 = 86_400_000;
/// Days from 1970-01-01 back to 1900-01-01, the datetime epoch.
const DAYS_TO_1900: i64 = -25_567;
/// Days from 1970-01-01 back to 0001-01-01, the date and datetime2 epoch.
const DAYS_TO_0001: i64 = -719_162;

/// A JS Date at milliseconds since the Unix epoch.
fn utc_millis(ms: i64) -> Cell {
    // Every SQL Server date is well inside chrono's range.
    UtcDateTime::from_timestamp_millis(ms).map_or(Cell::Null, Cell::Timestamp)
}

/// A date's midnight, in milliseconds since the Unix epoch.
fn date_millis(date: tiberius::time::Date) -> i64 {
    (DAYS_TO_0001 + i64::from(date.days())) * MS_PER_DAY
}

/// A time of day in whole milliseconds, truncated as tedious's Date.UTC
/// truncated its fractional milliseconds.
fn time_millis(time: tiberius::time::Time) -> i64 {
    let mut hundred_ns = time.increments();
    for _ in time.scale()..7 {
        hundred_ns = hundred_ns.saturating_mul(10);
    }
    i64::try_from(hundred_ns / 10_000).unwrap_or(i64::MAX)
}

/// A decimal or numeric value: the double nearest its exact text while
/// the value has at most [`MAX_NUMBER_DIGITS`] significant digits, which a
/// double round-trips; beyond that the exact text ([`decimal_text`]),
/// where a double loses digits (decimal(38,0) 10^38 - 1 read as 1e38).
/// Parsing the text, not tedious's word sums, also keeps high scales
/// right: 0.1 in decimal(38,38) is 0.1, not 0.09999999999999999.
fn numeric_cell(value: i128, scale: u8) -> Cell {
    let text = decimal_text(value, scale);
    if significant_digits(&text) > MAX_NUMBER_DIGITS {
        return Cell::Text(text);
    }
    // decimal_text always parses; keep the text if it ever does not.
    text.parse::<f64>().map_or(Cell::Text(text), Cell::Number)
}

/// A decimal's exact text as SQL Server prints it: a minus sign when
/// negative, the integer part ("0" at least), and for a scale above 0 a
/// point and exactly `scale` fraction digits, trailing zeros kept.
/// Not tiberius's Display, which writes "99.0" for 99 at scale 0.
fn decimal_text(value: i128, scale: u8) -> String {
    let sign = if value < 0 { "-" } else { "" };
    // unsigned_abs: i128::MIN has no positive i128 to negate to.
    let digits = value.unsigned_abs().to_string();
    let scale = usize::from(scale);
    if scale == 0 {
        return format!("{sign}{digits}");
    }
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (int, frac) = digits.split_at(digits.len() - scale);
    format!("{sign}{int}.{frac}")
}

/// JavaScript's Math.round: the nearest integer, halves rounded up.
fn js_round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

// --- one TLS flight, one TDS message ----------------------------------------

/// A TDS packet header's size.
const TDS_HEADER: usize = 8;
/// The TDS packet type that carries PRELOGIN and the TLS handshake.
const TDS_PRELOGIN: u8 = 0x12;
/// The packet size in force before login negotiates another.
const TDS_PRELOGIN_PACKET: usize = 4096;
/// The end-of-message status bit.
const TDS_EOM: u8 = 0x01;

/// The connection's byte stream, joining the TDS packets of each prelogin
/// flight into one message. tiberius wraps every TLS write it is flushed for
/// in a PRELOGIN packet of its own, and macOS's TLS stack flushes each
/// handshake record separately; SQL Server 2019 on Linux drops a handshake
/// whose flight arrives as several messages. So prelogin packets are held
/// until the client next reads and sent as one message, as Node's TLS stack
/// sent them. Everything after the prelogin passes straight through.
struct OneFlight<S> {
    inner: S,
    /// Prelogin packets written and not yet sent.
    held: Vec<u8>,
    /// Bytes ready to go out.
    out: Vec<u8>,
    /// Set by the first write that is not a prelogin packet.
    prelogin_done: bool,
}

impl<S> OneFlight<S> {
    fn new(inner: S) -> Self {
        OneFlight {
            inner,
            held: Vec::new(),
            out: Vec::new(),
            prelogin_done: false,
        }
    }
}

/// Whole TDS packets joined into one message (split again at the prelogin
/// packet size), or None when the bytes are not whole packets.
fn one_message(packets: &[u8]) -> Option<Vec<u8>> {
    let first = packets.get(..TDS_HEADER)?;
    let mut payload = Vec::with_capacity(packets.len());
    let mut rest = packets;
    while !rest.is_empty() {
        let header = rest.get(..TDS_HEADER)?;
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if len < TDS_HEADER || len > rest.len() {
            return None;
        }
        payload.extend_from_slice(&rest[TDS_HEADER..len]);
        rest = &rest[len..];
    }
    let chunks: Vec<&[u8]> = payload.chunks(TDS_PRELOGIN_PACKET - TDS_HEADER).collect();
    let last = chunks.len().saturating_sub(1);
    let mut out = Vec::with_capacity(payload.len() + TDS_HEADER * (last + 1));
    for (i, chunk) in chunks.into_iter().enumerate() {
        let len = u16::try_from(chunk.len() + TDS_HEADER).ok()?;
        out.push(first[0]);
        out.push(if i == last {
            first[1] | TDS_EOM
        } else {
            first[1] & !TDS_EOM
        });
        out.extend_from_slice(&len.to_be_bytes());
        // SPID and window as written; the packet id counts on.
        out.extend_from_slice(&first[4..6]);
        out.push(first[6].wrapping_add(i as u8));
        out.push(first[7]);
        out.extend_from_slice(chunk);
    }
    Some(out)
}

impl<S: futures_util::io::AsyncWrite + Unpin> OneFlight<S> {
    /// Sends what is held and pending, then flushes.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            match one_message(&held) {
                Some(message) => self.out.extend_from_slice(&message),
                None => self.out.extend_from_slice(&held),
            }
        }
        while !self.out.is_empty() {
            let written = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.out))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out.drain(..written);
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn has_unsent(&self) -> bool {
        !self.held.is_empty() || !self.out.is_empty()
    }
}

impl<S> futures_util::io::AsyncRead for OneFlight<S>
where
    S: futures_util::io::AsyncRead + futures_util::io::AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.has_unsent() {
            ready!(this.poll_send(cx))?;
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: futures_util::io::AsyncWrite + Unpin> futures_util::io::AsyncWrite for OneFlight<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // tiberius hands over each prelogin packet whole, in one write.
        if !this.prelogin_done && buf.first() == Some(&TDS_PRELOGIN) {
            this.held.extend_from_slice(buf);
            return Poll::Ready(Ok(buf.len()));
        }
        this.prelogin_done = true;
        if this.has_unsent() {
            ready!(this.poll_send(cx))?;
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.prelogin_done && !this.held.is_empty() {
            // Held until the client reads: the rest of the flight may follow.
            return Poll::Ready(Ok(()));
        }
        this.poll_send(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_send(cx))?;
        Pin::new(&mut this.inner).poll_close(cx)
    }
}

// --- catalog SQL, as mssql.ts wrote it --------------------------------------

/// One catalog query: the section it fills, its SQL and its parameters.
#[derive(Debug, PartialEq)]
struct CatalogSection {
    key: &'static str,
    q: String,
    args: Vec<String>,
}

/// Appends an optional schema filter with the next positional placeholder.
fn with_schema(q: String, mut args: Vec<String>, clause: &str, val: &str) -> (String, Vec<String>) {
    if val.is_empty() {
        return (q, args);
    }
    args.push(val.to_owned());
    (format!("{q}{clause}@P{}", args.len()), args)
}

fn list_tables_query(schema: &str) -> (String, Vec<String>) {
    let mut q = "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW')".to_owned();
    let mut args = Vec::new();
    if !schema.is_empty() {
        q += " AND table_schema = @P1";
        args.push(schema.to_owned());
    }
    q += " ORDER BY table_schema, table_name";
    (q, args)
}

fn ms_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        let mut q = "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW') AND LOWER(table_name) LIKE '%' + LOWER(@P1) + '%'".to_owned();
        let mut args = vec![pattern.to_owned()];
        if !schema.is_empty() {
            q += " AND table_schema = @P2";
            args.push(schema.to_owned());
        }
        q += " ORDER BY table_schema, table_name";
        secs.push(CatalogSection {
            key: "tables",
            q,
            args,
        });
    }
    if kind.is_empty() || kind == "column" {
        let mut q = "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns WHERE LOWER(column_name) LIKE '%' + LOWER(@P1) + '%'".to_owned();
        let mut args = vec![pattern.to_owned()];
        if !schema.is_empty() {
            q += " AND table_schema = @P2";
            args.push(schema.to_owned());
        }
        q += " ORDER BY table_schema, table_name, ordinal_position";
        secs.push(CatalogSection {
            key: "columns",
            q,
            args,
        });
    }
    secs
}

// information_schema cannot pair multi-column FKs reliably on SQL Server (no
// position_in_unique_constraint), so the sys catalog is used instead.
const MS_FK: &str = "SELECT fk.name AS constraint_name, SCHEMA_NAME(t.schema_id) AS from_schema, t.name AS from_table, pc.name AS column_name, SCHEMA_NAME(rt.schema_id) AS ref_schema, rt.name AS ref_table, rc.name AS ref_column FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id JOIN sys.tables t ON t.object_id = fk.parent_object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id";

fn ms_describe(table: &str, schema: &str) -> Vec<CatalogSection> {
    let table_arg = || vec![table.to_owned()];
    let mut secs = Vec::new();

    let (q, args) = with_schema(
        "SELECT column_name, data_type, is_nullable, character_maximum_length, numeric_precision, numeric_scale, column_default FROM information_schema.columns WHERE table_name = @P1".to_owned(),
        table_arg(),
        " AND table_schema = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "columns",
        q: q + " ORDER BY ordinal_position",
        args,
    });

    let (q, args) = with_schema(
        "SELECT tc.constraint_name, tc.constraint_type, kcu.column_name, kcu.ordinal_position FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON kcu.constraint_name = tc.constraint_name AND kcu.constraint_schema = tc.constraint_schema WHERE tc.table_name = @P1 AND tc.constraint_type IN ('PRIMARY KEY', 'UNIQUE')".to_owned(),
        table_arg(),
        " AND tc.table_schema = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "constraints",
        q: q + " ORDER BY tc.constraint_name, kcu.ordinal_position",
        args,
    });

    let (q, args) = with_schema(
        format!("{MS_FK} WHERE t.name = @P1"),
        table_arg(),
        " AND SCHEMA_NAME(t.schema_id) = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "foreign_keys",
        q: q + " ORDER BY fk.name, fkc.constraint_column_id",
        args,
    });

    let (q, args) = with_schema(
        format!("{MS_FK} WHERE rt.name = @P1"),
        table_arg(),
        " AND SCHEMA_NAME(rt.schema_id) = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "referenced_by",
        q: q + " ORDER BY fk.name, fkc.constraint_column_id",
        args,
    });

    let (q, args) = with_schema(
        "SELECT i.name AS index_name, i.is_unique, i.is_primary_key, i.type_desc, c.name AS column_name, ic.key_ordinal, ic.is_included_column FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE i.name IS NOT NULL AND t.name = @P1".to_owned(),
        table_arg(),
        " AND SCHEMA_NAME(t.schema_id) = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "indexes",
        q: q + " ORDER BY i.name, ic.key_ordinal",
        args,
    });

    secs
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;
    use tiberius::Uuid;
    use tiberius::numeric::Numeric;
    use tiberius::time::{Date, DateTime, DateTime2, DateTimeOffset, SmallDateTime, Time};
    use tiberius::xml::XmlData;

    use super::*;
    use crate::config::load_config;
    use crate::db::normalize::iso_millis;
    use crate::json::stringify_pretty;

    /// A sqlserver config from DB_* variables on top of a minimal DSN setup.
    fn cfg_with(env: &[(&str, &str)]) -> ResolvedConfig {
        let mut vars = vec![("DB_DRIVER", "sqlserver"), ("DB_DSN", "sqlserver://h")];
        vars.extend_from_slice(env);
        load_config(|k| {
            vars.iter()
                .rev()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap()
    }

    fn settings(dsn: &str) -> MssqlSettings {
        mssql_settings(&parse_dsn(SqlDriver::SqlServer, dsn).unwrap())
    }

    #[test]
    fn settings_fill_in_mssqls_defaults() {
        let s = settings("sqlserver://u:p@db.example.com");
        assert_eq!(
            s,
            MssqlSettings {
                host: "db.example.com".to_owned(),
                port: Some(1433),
                database: None,
                encrypt: false,
                trust_server_certificate: false,
                instance_name: None,
                app_name: "node-mssql".to_owned(),
            }
        );
        assert_eq!(s.target(), "db.example.com:1433");
    }

    #[test]
    fn settings_take_the_port_and_database_from_the_dsn() {
        let s = settings("sqlserver://u:p@db:51433?database=app");
        assert_eq!((s.port, s.database.as_deref()), (Some(51433), Some("app")));
        assert_eq!(s.target(), "db:51433");
        assert_eq!(
            settings("sqlserver://db/fromPath").database.as_deref(),
            Some("fromPath")
        );
        assert_eq!(settings("sqlserver://db?database=").database, None);
    }

    #[test]
    fn options_read_true_and_false_as_mssqls_bool() {
        let encrypt = |value: &str| settings(&format!("sqlserver://h?encrypt={value}")).encrypt;
        for value in ["true", "TRUE", "1", "yes", "Yes", "strict"] {
            assert!(encrypt(value), "{value}");
        }
        for value in ["false", "0", "no", "disable", "DISABLE", "maybe", "", "on"] {
            assert!(!encrypt(value), "{value}");
        }
        assert!(!settings("sqlserver://h").encrypt, "absent: the fallback");
        let trust = |value: &str| {
            settings(&format!("sqlserver://h?TrustServerCertificate={value}"))
                .trust_server_certificate
        };
        assert!(trust("true"));
        assert!(!trust("nope"));
    }

    #[test]
    fn encryption_follows_encrypt_and_trustservercertificate() {
        let tls = |query: &str| settings(&format!("sqlserver://h{query}")).encryption();
        // Login-only encryption validates nothing, as tedious did.
        assert_eq!(tls(""), (EncryptionLevel::Off, true));
        assert_eq!(
            tls("?encrypt=false&trustservercertificate=false"),
            (EncryptionLevel::Off, true)
        );
        assert_eq!(tls("?encrypt=true"), (EncryptionLevel::Required, false));
        assert_eq!(
            tls("?encrypt=true&trustservercertificate=true"),
            (EncryptionLevel::Required, true)
        );
        assert_eq!(
            tls("?encrypt=strict&trustservercertificate=yes"),
            (EncryptionLevel::Required, true)
        );
    }

    #[test]
    fn an_instance_name_replaces_the_port() {
        let s = settings("sqlserver://h:1500?instance=SQLEXPRESS");
        assert_eq!(
            (s.instance_name.as_deref(), s.port),
            (Some("SQLEXPRESS"), None)
        );
        assert_eq!(s.target(), "h\\SQLEXPRESS");
        let s = settings("sqlserver://h?instancename=Other");
        assert_eq!(s.instance_name.as_deref(), Some("Other"));
        // mssql took "instance" whenever it was present, even empty, and an
        // empty instance name left the port in place.
        let s = settings("sqlserver://h?instance=&instancename=Other");
        assert_eq!((s.instance_name, s.port), (None, Some(1433)));
    }

    #[test]
    fn the_app_name_comes_from_app_name_or_appname() {
        assert_eq!(settings("sqlserver://h?app%20name=tool").app_name, "tool");
        assert_eq!(settings("sqlserver://h?appname=other").app_name, "other");
        assert_eq!(settings("sqlserver://h?app+name=a&appname=b").app_name, "a");
        assert_eq!(settings("sqlserver://h?appname=").app_name, "node-mssql");
    }

    fn iso(cell: Cell) -> String {
        match cell {
            Cell::Timestamp(t) => iso_millis(&t),
            other => panic!("not a timestamp: {other:?}"),
        }
    }

    #[test]
    fn integers_bits_and_floats_are_numbers_and_bigint_is_text() {
        assert_eq!(cell(ColumnData::U8(Some(255))), Cell::Number(255.0));
        assert_eq!(cell(ColumnData::I16(Some(-2))), Cell::Number(-2.0));
        assert_eq!(
            cell(ColumnData::I32(Some(i32::MIN))),
            Cell::Number(-2147483648.0)
        );
        assert_eq!(
            cell(ColumnData::I64(Some(i64::MAX))),
            Cell::Text("9223372036854775807".to_owned())
        );
        // tedious read real as a float32: the exact widening.
        assert_eq!(
            cell(ColumnData::F32(Some(1.1))),
            Cell::Number(1.100000023841858)
        );
        assert_eq!(cell(ColumnData::F64(Some(2.25))), Cell::Number(2.25));
        assert_eq!(cell(ColumnData::Bit(Some(true))), Cell::Bool(true));
    }

    #[test]
    fn text_guid_binary_and_xml() {
        assert_eq!(
            cell(ColumnData::String(Some("é".into()))),
            Cell::Text("é".to_owned())
        );
        let guid = Uuid::parse_str("6f9619ff-8b86-d011-b42d-00c04fc964ff").unwrap();
        assert_eq!(
            cell(ColumnData::Guid(Some(guid))),
            Cell::Text("6F9619FF-8B86-D011-B42D-00C04FC964FF".to_owned())
        );
        assert_eq!(
            cell(ColumnData::Binary(Some(b"hello"[..].into()))),
            Cell::Bytes(b"hello".to_vec())
        );
        let xml = XmlData::new("<a/>");
        assert_eq!(
            cell(ColumnData::Xml(Some(std::borrow::Cow::Owned(xml)))),
            Cell::Text("<a/>".to_owned())
        );
    }

    #[test]
    fn every_kind_of_null_is_null() {
        let nulls = [
            ColumnData::U8(None),
            ColumnData::I16(None),
            ColumnData::I32(None),
            ColumnData::I64(None),
            ColumnData::F32(None),
            ColumnData::F64(None),
            ColumnData::Bit(None),
            ColumnData::String(None),
            ColumnData::Guid(None),
            ColumnData::Binary(None),
            ColumnData::Numeric(None),
            ColumnData::Xml(None),
            ColumnData::DateTime(None),
            ColumnData::SmallDateTime(None),
            ColumnData::Time(None),
            ColumnData::Date(None),
            ColumnData::DateTime2(None),
            ColumnData::DateTimeOffset(None),
        ];
        for data in nulls {
            let shown = format!("{data:?}");
            assert_eq!(cell(data), Cell::Null, "{shown}");
        }
    }

    #[test]
    fn numerics_up_to_15_significant_digits_are_the_nearest_double() {
        let number = |value: i128, scale: u8| match cell(ColumnData::Numeric(Some(
            Numeric::new_with_scale(value, scale),
        ))) {
            Cell::Number(x) => x,
            other => panic!("{other:?}"),
        };
        // Each golden is the double nearest the exact decimal value.
        assert_eq!(number(1250, 2), 12.5);
        assert_eq!(number(-1250, 2), -12.5);
        assert_eq!(number(0, 4), 0.0);
        assert_eq!(number(123456789012345, 0), 123456789012345.0);
        // 1.5 in decimal(38,20): trailing zeros are not significant.
        assert_eq!(number(150000000000000000000, 20), 1.5);
        // High scales, which tedious read wrong (0.1 as 0.09999999999999999).
        assert_eq!(number(10i128.pow(37), 38), 0.1);
        assert_eq!(number(3 * 10i128.pow(37), 38), 0.3);
        assert_eq!(number(7 * 10i128.pow(30), 31), 0.7);
        assert_eq!(number(123456789012345, 15), 0.123456789012345);
    }

    #[test]
    fn numerics_past_15_significant_digits_are_exact_text() {
        let text = |value: i128, scale: u8| match cell(ColumnData::Numeric(Some(
            Numeric::new_with_scale(value, scale),
        ))) {
            Cell::Text(s) => s,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            text(12345678901234567890123456789012345678, 0),
            "12345678901234567890123456789012345678"
        );
        assert_eq!(text(123456789012345678, 6), "123456789012.345678");
        assert_eq!(text(18446744073709551615, 0), "18446744073709551615");
        assert_eq!(
            text(79228162514264337593543950335, 10),
            "7922816251426433759.3543950335"
        );
        assert_eq!(
            text(-99999999999999999999999999999999999999, 38),
            "-0.99999999999999999999999999999999999999"
        );
        assert_eq!(
            text(99999999999999999999999999999999999999, 0),
            "99999999999999999999999999999999999999"
        );
        // 2^53 + 1, which a double cannot hold: an ID in a numeric(19,0) column.
        assert_eq!(text(9007199254740993, 0), "9007199254740993");
    }

    #[test]
    fn decimal_text_writes_every_digit_of_the_scale() {
        assert_eq!(
            decimal_text(99999999999999999999999999999999999999, 0),
            "99999999999999999999999999999999999999"
        );
        assert_eq!(
            decimal_text(-12345678901234567890, 2),
            "-123456789012345678.90"
        );
        assert_eq!(
            decimal_text(12345678901234567, 20),
            "0.00012345678901234567"
        );
        assert_eq!(decimal_text(1250, 2), "12.50");
        assert_eq!(decimal_text(5, 3), "0.005");
        assert_eq!(decimal_text(0, 0), "0");
        assert_eq!(decimal_text(0, 2), "0.00");
        // No panic: i128::MIN has no positive i128.
        assert_eq!(
            decimal_text(i128::MIN, 0),
            "-170141183460469231731687303715884105728"
        );
    }

    #[test]
    fn datetime_rounds_its_three_hundredths_to_milliseconds() {
        // 2026-07-29 is day 46230 after 1900-01-01.
        let at = |days, fragments| {
            iso(cell(ColumnData::DateTime(Some(DateTime::new(
                days, fragments,
            )))))
        };
        assert_eq!(at(46230, 1), "2026-07-29T00:00:00.003Z");
        assert_eq!(at(46230, 2), "2026-07-29T00:00:00.007Z");
        assert_eq!(at(46230, 299), "2026-07-29T00:00:00.997Z");
        assert_eq!(at(46230, 25_919_999), "2026-07-29T23:59:59.997Z");
        assert_eq!(at(-53690, 0), "1753-01-01T00:00:00.000Z");
    }

    #[test]
    fn smalldatetime_and_date_are_utc() {
        let sdt = SmallDateTime::new(46230, 754);
        assert_eq!(
            iso(cell(ColumnData::SmallDateTime(Some(sdt)))),
            "2026-07-29T12:34:00.000Z"
        );
        let date = |days| iso(cell(ColumnData::Date(Some(Date::new(days)))));
        assert_eq!(date(0), "0001-01-01T00:00:00.000Z");
        assert_eq!(date(739_825), "2026-07-29T00:00:00.000Z");
    }

    #[test]
    fn time_is_the_unix_epoch_day_truncated_to_milliseconds() {
        let time =
            |increments, scale| iso(cell(ColumnData::Time(Some(Time::new(increments, scale)))));
        assert_eq!(time(452_967_891_234, 7), "1970-01-01T12:34:56.789Z");
        assert_eq!(time(45_296_789, 3), "1970-01-01T12:34:56.789Z");
        assert_eq!(time(45_296, 0), "1970-01-01T12:34:56.000Z");
        assert_eq!(time(863_999_999_999, 7), "1970-01-01T23:59:59.999Z");
    }

    #[test]
    fn datetime2_and_datetimeoffset_are_the_utc_instant_truncated_to_milliseconds() {
        let dt2 = |days, increments| DateTime2::new(Date::new(days), Time::new(increments, 7));
        assert_eq!(
            iso(cell(ColumnData::DateTime2(Some(dt2(
                739_825,
                452_967_891_234
            ))))),
            "2026-07-29T12:34:56.789Z"
        );
        assert_eq!(
            iso(cell(ColumnData::DateTime2(Some(dt2(
                3_652_058,
                863_999_999_999
            ))))),
            "9999-12-31T23:59:59.999Z"
        );
        // The stored datetime2 is UTC; the offset only says how it was written.
        let dto = DateTimeOffset::new(dt2(739_825, 452_967_891_234), 120);
        assert_eq!(
            iso(cell(ColumnData::DateTimeOffset(Some(dto)))),
            "2026-07-29T12:34:56.789Z"
        );
    }

    #[test]
    fn js_round_rounds_half_up() {
        let cases = [
            (0.5, 1.0),
            (1.5, 2.0),
            (2.5, 3.0),
            (-0.5, 0.0),
            (-1.5, -1.0),
            (0.49999999999999994, 0.0),
            (996.6666666666667, 997.0),
        ];
        for (x, want) in cases {
            assert_eq!(js_round(x), want, "{x}");
        }
    }

    #[test]
    fn the_timeout_error_is_tedious_wording() {
        let message = |d| timeout_error(d).to_string();
        assert_eq!(
            message(Duration::from_secs(1)),
            "Timeout: Request failed to complete in 1000ms"
        );
        assert_eq!(
            message(Duration::from_millis(1500)),
            "Timeout: Request failed to complete in 1500ms"
        );
        assert_eq!(
            message(Duration::from_micros(100)),
            "Timeout: Request failed to complete in 0.1ms"
        );
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    fn text(s: &str) -> ColumnData<'static> {
        ColumnData::String(Some(s.to_owned().into()))
    }

    #[test]
    fn a_result_set_keys_its_columns_once_in_javascript_order() {
        let mut sets = ResultSets::default();
        assert_eq!(
            sets.start(names(&["dup", "2", "dup", ""])),
            names(&["2", "dup", ""])
        );
        let raw = sets
            .row(vec![
                text("a"),
                ColumnData::I32(Some(1)),
                text("b"),
                ColumnData::I32(None),
            ])
            .unwrap();
        let mut collector = RowCollector::with_caps(10, 0, 0);
        collector.set_columns(names(&["2", "dup", ""]));
        assert!(collector.add(&raw));
        assert_eq!(
            collector.finish().rows,
            [json!({"2": 1, "dup": ["a", "b"], "": null})]
        );
        assert_eq!(sets.finish(), None);
    }

    #[test]
    fn for_json_chunks_become_one_row_when_the_result_set_ends() {
        let mut sets = ResultSets::default();
        let column = "JSON_F52E2B61-18A1-11d1-B105-00805F49916B";
        assert_eq!(sets.start(names(&[column])), names(&[column]));
        assert_eq!(sets.row(vec![text("[{\"a\":")]), None);
        assert_eq!(sets.row(vec![text("1}]")]), None);
        assert_eq!(sets.row(vec![ColumnData::String(None)]), None);
        let joined = sets.finish().unwrap();
        assert_eq!(
            joined.get(column),
            Some(&Cell::Text("[{\"a\":1}]".to_owned()))
        );
        assert_eq!(sets.finish(), None, "only once");

        // An empty FOR XML result is still one row, holding "".
        let column = "XML_F52E2B61-18A1-11d1-B105-00805F49916B";
        sets.start(names(&[column]));
        let joined = sets.finish().unwrap();
        assert_eq!(joined.get(column), Some(&Cell::Text(String::new())));

        // A second column, or another name, is an ordinary result set.
        sets.start(names(&[column, "x"]));
        assert!(sets.row(vec![text("a"), text("b")]).is_some());
        assert_eq!(sets.finish(), None);
    }

    #[test]
    fn describe_numbers_the_schema_placeholder_after_the_table() {
        let secs = ms_describe("gadgets", "dbo");
        let keys: Vec<_> = secs.iter().map(|s| s.key).collect();
        assert_eq!(
            keys,
            [
                "columns",
                "constraints",
                "foreign_keys",
                "referenced_by",
                "indexes"
            ]
        );
        assert_eq!(
            secs[0].q,
            "SELECT column_name, data_type, is_nullable, character_maximum_length, numeric_precision, numeric_scale, column_default FROM information_schema.columns WHERE table_name = @P1 AND table_schema = @P2 ORDER BY ordinal_position"
        );
        assert_eq!(
            secs[1].q,
            "SELECT tc.constraint_name, tc.constraint_type, kcu.column_name, kcu.ordinal_position FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON kcu.constraint_name = tc.constraint_name AND kcu.constraint_schema = tc.constraint_schema WHERE tc.table_name = @P1 AND tc.constraint_type IN ('PRIMARY KEY', 'UNIQUE') AND tc.table_schema = @P2 ORDER BY tc.constraint_name, kcu.ordinal_position"
        );
        assert_eq!(
            secs[2].q,
            format!(
                "{MS_FK} WHERE t.name = @P1 AND SCHEMA_NAME(t.schema_id) = @P2 ORDER BY fk.name, fkc.constraint_column_id"
            )
        );
        assert_eq!(
            secs[3].q,
            format!(
                "{MS_FK} WHERE rt.name = @P1 AND SCHEMA_NAME(rt.schema_id) = @P2 ORDER BY fk.name, fkc.constraint_column_id"
            )
        );
        assert_eq!(
            secs[4].q,
            "SELECT i.name AS index_name, i.is_unique, i.is_primary_key, i.type_desc, c.name AS column_name, ic.key_ordinal, ic.is_included_column FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE i.name IS NOT NULL AND t.name = @P1 AND SCHEMA_NAME(t.schema_id) = @P2 ORDER BY i.name, ic.key_ordinal"
        );
        assert!(secs.iter().all(|s| s.args == ["gadgets", "dbo"]));

        let secs = ms_describe("gadgets", "");
        assert_eq!(
            secs[0].q,
            "SELECT column_name, data_type, is_nullable, character_maximum_length, numeric_precision, numeric_scale, column_default FROM information_schema.columns WHERE table_name = @P1 ORDER BY ordinal_position"
        );
        assert!(secs.iter().all(|s| s.args == ["gadgets"]));
    }

    #[test]
    fn search_builds_the_sections_its_kind_asks_for() {
        let keys = |kind| {
            ms_search("w", kind, "")
                .iter()
                .map(|s| s.key)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(""), ["tables", "columns"]);
        assert_eq!(keys("table"), ["tables"]);
        assert_eq!(keys("column"), ["columns"]);

        let secs = ms_search("w", "", "dbo");
        assert_eq!(
            secs[0].q,
            "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW') AND LOWER(table_name) LIKE '%' + LOWER(@P1) + '%' AND table_schema = @P2 ORDER BY table_schema, table_name"
        );
        assert_eq!(
            secs[1].q,
            "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns WHERE LOWER(column_name) LIKE '%' + LOWER(@P1) + '%' AND table_schema = @P2 ORDER BY table_schema, table_name, ordinal_position"
        );
        assert!(secs.iter().all(|s| s.args == ["w", "dbo"]));
        let secs = ms_search("w", "", "");
        assert!(
            secs[0]
                .q
                .ends_with("+ '%' ORDER BY table_schema, table_name"),
            "{}",
            secs[0].q
        );
        assert!(secs.iter().all(|s| s.args == ["w"]));
    }

    #[test]
    fn list_tables_filters_by_schema_only_when_given() {
        let (q, args) = list_tables_query("");
        assert_eq!(
            q,
            "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW') ORDER BY table_schema, table_name"
        );
        assert!(args.is_empty());
        let (q, args) = list_tables_query("dbo");
        assert!(
            q.ends_with(" AND table_schema = @P1 ORDER BY table_schema, table_name"),
            "{q}"
        );
        assert_eq!(args, ["dbo"]);
    }

    /// A TDS packet: type, status, length, SPID 0, the given id, window 0.
    fn packet(ty: u8, status: u8, id: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![ty, status];
        p.extend_from_slice(&u16::try_from(payload.len() + 8).unwrap().to_be_bytes());
        p.extend_from_slice(&[0, 0, id, 0]);
        p.extend_from_slice(payload);
        p
    }

    #[test]
    fn one_message_joins_whole_packets() {
        let mut held = packet(0x12, 1, 0, b"key exchange");
        held.extend(packet(0x12, 1, 0, b"ccs"));
        held.extend(packet(0x12, 1, 0, b"finished"));
        assert_eq!(
            one_message(&held),
            Some(packet(0x12, 1, 0, b"key exchangeccsfinished"))
        );
        let single = packet(0x12, 1, 0, b"hello");
        assert_eq!(one_message(&single), Some(single.clone()));
    }

    #[test]
    fn one_message_splits_at_the_prelogin_packet_size() {
        let big = vec![7u8; 5000];
        let mut held = packet(0x12, 1, 0, &big[..3000]);
        held.extend(packet(0x12, 1, 0, &big[3000..]));
        let mut want = packet(0x12, 0, 0, &big[..4088]);
        want.extend(packet(0x12, 1, 1, &big[4088..]));
        assert_eq!(one_message(&held), Some(want));
    }

    #[test]
    fn one_message_refuses_what_is_not_whole_packets() {
        let mut cut = packet(0x12, 1, 0, b"hello");
        cut.pop();
        assert_eq!(one_message(&cut), None);
        assert_eq!(one_message(&[0x12, 1, 0]), None);
        assert_eq!(
            one_message(&packet(0x12, 1, 0, b"x")[..8]),
            None,
            "a length past the end"
        );
        assert_eq!(
            one_message(&[0x12, 1, 0, 4, 0, 0, 0, 0]),
            None,
            "a length under the header"
        );
    }

    #[tokio::test]
    async fn one_flight_sends_held_prelogin_packets_as_one_message_on_read() {
        use futures_util::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let mut stream = OneFlight::new(client.compat());
        stream
            .write_all(&packet(0x12, 1, 0, b"key exchange"))
            .await
            .unwrap();
        stream.flush().await.unwrap();
        stream
            .write_all(&packet(0x12, 1, 0, b"finished"))
            .await
            .unwrap();
        stream.flush().await.unwrap();

        server.write_all(b"reply").await.unwrap();
        let mut reply = [0u8; 5];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"reply");
        let want = packet(0x12, 1, 0, b"key exchangefinished");
        let mut sent = vec![0u8; want.len()];
        server.read_exact(&mut sent).await.unwrap();
        assert_eq!(
            sent, want,
            "the flight went out as one message before the read"
        );

        // After the prelogin, packets pass straight through.
        let login = packet(0x10, 1, 1, b"login");
        stream.write_all(&login).await.unwrap();
        stream.flush().await.unwrap();
        let mut sent = vec![0u8; login.len()];
        server.read_exact(&mut sent).await.unwrap();
        assert_eq!(sent, login);
        let later = packet(0x12, 1, 2, b"not held now");
        stream.write_all(&later).await.unwrap();
        stream.flush().await.unwrap();
        let mut sent = vec![0u8; later.len()];
        server.read_exact(&mut sent).await.unwrap();
        assert_eq!(sent, later);
    }

    // --- live, against the R-MSSQL container ------------------------------
    //
    // DB_MCP_TEST_MSSQL_DSN='sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master' \
    //     cargo test --lib db::mssql -- --ignored

    fn live_dsn() -> String {
        std::env::var("DB_MCP_TEST_MSSQL_DSN").unwrap_or_else(|_| {
            panic!(
                "DB_MCP_TEST_MSSQL_DSN is not set: start SQL Server 2019 (the R-MSSQL recipe) and set it, e.g. sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master"
            )
        })
    }

    /// An adapter on the live database, with extra DB_* settings.
    async fn live(env: &[(&str, &str)]) -> MssqlAdapter {
        let dsn = live_dsn();
        let mut vars = vec![("DB_DSN", dsn.as_str())];
        vars.extend_from_slice(env);
        MssqlAdapter::open(cfg_with(&vars), &dsn).await.unwrap()
    }

    /// The live DSN with extra query options.
    fn live_dsn_with(options: &str) -> String {
        let dsn = live_dsn();
        let separator = if dsn.contains('?') { '&' } else { '?' };
        format!("{dsn}{separator}{options}")
    }

    fn pretty<T: serde::Serialize>(result: &T) -> String {
        stringify_pretty(&serde_json::to_value(result).unwrap())
    }

    /// The session a read runs on, unique to its connection (a session id
    /// alone is taken by the next connection once its session closes).
    async fn session(db: &MssqlAdapter) -> serde_json::Value {
        let sql = "SELECT CAST(@@SPID AS varchar(10)) + '@' + CONVERT(varchar(30), login_time, 126) AS s FROM sys.dm_exec_sessions WHERE session_id = @@SPID";
        db.run_read(sql).await.unwrap().rows[0]["s"].clone()
    }

    /// Each read still gets its own result: a connection left out of step
    /// with the server would answer with the previous one's.
    async fn assert_in_step(db: &MssqlAdapter) {
        for n in [7, 8] {
            let read = db.run_read(&format!("SELECT {n} AS n")).await.unwrap();
            assert_eq!(read.rows, [json!({ "n": n })]);
        }
    }

    /// The TypeScript build's output for this read on the R-MSSQL table.
    const WIDGETS_JSON: &str = "{\n  \"columns\": [\n    \"id\",\n    \"name\"\n  ],\n  \"rows\": [\n    {\n      \"id\": 1,\n      \"name\": \"one\"\n    },\n    {\n      \"id\": 2,\n      \"name\": \"two\"\n    }\n  ],\n  \"row_count\": 2\n}";

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_open_and_probe() {
        let db = live(&[]).await;
        let version = db.probe().await.unwrap();
        assert!(
            version.starts_with("Microsoft SQL Server 2019"),
            "{version}"
        );
        db.close().await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_open_fails_when_nothing_listens() {
        let Err(err) = MssqlAdapter::open(cfg_with(&[]), "sqlserver://u:p@127.0.0.1:1").await
        else {
            panic!("opened a connection to port 1");
        };
        let message = error_message(&err);
        assert!(message.contains("Connection refused"), "{message}");
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_sessions_start_with_tediouss_options() {
        let db = live(&[]).await;
        let sql = "SELECT CAST(SESSIONPROPERTY('ARITHABORT') AS int) AS arithabort, CASE WHEN @@OPTIONS & 1024 = 1024 THEN 1 ELSE 0 END AS ansi_null_dflt_on, @@TEXTSIZE AS text_size, @@DATEFIRST AS date_first";
        let expected = [
            json!({"arithabort": 1, "ansi_null_dflt_on": 1, "text_size": 2147483647, "date_first": 7}),
        ];
        assert_eq!(db.run_read(sql).await.unwrap().rows, expected);
        // The explain connection too: the options change plans.
        let plan = db.explain("SELECT id FROM widgets").await.unwrap();
        assert!(plan.row_count > 0);
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_run_read_matches_the_typescript_build() {
        let db = live(&[]).await;
        let result = db
            .run_read("SELECT id, name FROM widgets ORDER BY id")
            .await
            .unwrap();
        assert_eq!(pretty(&result), WIDGETS_JSON);
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_the_row_cap_stops_a_large_read() {
        let db = live(&[("DB_MAX_ROWS", "5")]).await;
        let started = Instant::now();
        let result = db
            .run_read("SELECT a.object_id FROM sys.all_objects a CROSS JOIN sys.all_objects b")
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
        assert_in_step(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_run_write_reports_rows_affected() {
        let db = live(&[]).await;
        let update = db
            .run_write("UPDATE widgets SET name = name WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(
            pretty(&update),
            "{\n  \"rows\": [],\n  \"row_count\": 0,\n  \"rows_affected\": 1\n}"
        );
        let none = db
            .run_write("UPDATE widgets SET name = name WHERE id = -1")
            .await
            .unwrap();
        assert_eq!(none.rows_affected, Some(0));
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_a_database_error_is_the_server_message_and_keeps_the_connection() {
        let db = live(&[]).await;
        let before = session(&db).await;
        let read = db
            .run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(read.to_string(), "Invalid object name 'no_such_widget'.");
        let write = db
            .run_write("DELETE FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(write.to_string(), "Invalid object name 'no_such_widget'.");
        let section = db.describe_table("gadgets", "").await.unwrap();
        assert_eq!(section.0.len(), 5);
        assert_eq!(session(&db).await, before);
        assert_in_step(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_explain_returns_the_plan_on_its_own_connection() {
        let db = live(&[]).await;
        let before = session(&db).await;
        let plan = db.explain("SELECT id FROM widgets").await.unwrap();
        let columns = plan.columns.clone().unwrap();
        assert!(columns.iter().any(|c| c == "StmtText"), "{columns:?}");
        assert!(!columns.iter().any(|c| c == "id"), "{columns:?}");
        assert!(plan.row_count > 0);
        assert!(plan.rows.iter().all(|row| row.get("id").is_none()));
        // The pooled connection never saw SHOWPLAN: it still returns data.
        assert_eq!(session(&db).await, before);
        let read = db
            .run_read("SELECT id FROM widgets WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(read.rows, [json!({"id": 1})]);
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_a_timeout_fails_the_request_and_the_pool_still_serves() {
        let db = live(&[("DB_QUERY_TIMEOUT", "1s")]).await;
        let started = Instant::now();
        let err = db
            .run_read("WAITFOR DELAY '00:00:05'; SELECT 1 AS one")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Timeout: Request failed to complete in 1000ms"
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert_in_step(&db).await;
        let err = db.run_write("WAITFOR DELAY '00:00:05'").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Timeout: Request failed to complete in 1000ms"
        );
        assert_in_step(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_encrypt_true_verifies_the_certificate_unless_trusted() {
        let Err(err) = MssqlAdapter::open(cfg_with(&[]), &live_dsn_with("encrypt=true")).await
        else {
            panic!("trusted the container's self-signed certificate");
        };
        let message = error_message(&err);
        assert!(message.contains("certificate"), "{message}");
        let db = MssqlAdapter::open(
            cfg_with(&[]),
            &live_dsn_with("encrypt=true&trustservercertificate=true"),
        )
        .await
        .unwrap();
        assert!(
            db.probe()
                .await
                .unwrap()
                .starts_with("Microsoft SQL Server")
        );
    }
}
