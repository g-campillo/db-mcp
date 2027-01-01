//! SQL Server through tiberius. Reads stream rows and cancel via TDS Attention
//! once a cap or deadline is hit, so row and byte caps bound what is fetched as
//! well as what is returned. Writes run inside explicit transactions so row
//! guards are verified before commit and cancelled or failed writes roll back.
//! Temporal values without a time zone keep their wall-clock fields without
//! shifting or adding `Z`; `datetimeoffset` renders in UTC.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::{Datelike, Days, NaiveDate, TimeDelta, Timelike};
use futures_util::{Stream, StreamExt, TryStreamExt};
use serde_json::Value;
use tiberius::{
    AuthMethod, Client, ColumnData, Config, EncryptionLevel, QueryItem, QueryStream, SqlBrowser,
    ToSql,
};
use tokio::net::TcpStream;
use tokio::time::Instant as TokioInstant;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedConfig;
use crate::db::normalize::{Cell, MAX_NUMBER_DIGITS, significant_digits, truncate_utf8};
use crate::db::pool::{Pool, Pooled};
use crate::db::rows::{RawRow, RowCollector, affected_result};
use crate::db::{DbAdapter, ExecutionOptions, QueryResult, SectionResult, unique_column_names};
use crate::drivers::SqlDriver;
use crate::dsn::{DsnParts, parse_dsn};
use crate::errors::error_message;
use crate::permissions::StatementPlan;

/// Pool settings: at most 5 connections, idle ones closed after 5 minutes,
/// 10 seconds to establish a new TCP + TDS session.
const MAX_CONNECTIONS: usize = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the server to acknowledge a TDS Attention, close, or
/// rollback before dropping the connection.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PORT: u16 = 1433;
/// Application name sent at login when the DSN omits one.
const DEFAULT_APP_NAME: &str = "db-mcp";

/// Safety ceiling for joining chunked `FOR JSON` / `FOR XML` output when both
/// `max_cell_bytes` and `max_result_bytes` are disabled (0).
const MAX_CHUNKED_BYTES: usize = 1024 * 1024;

/// Shared wording for uncertain write commits; `tools.rs` detects `"outcome unknown"`
/// to record an `"unknown"` audit event.
const OUTCOME_UNKNOWN: &str = "write outcome unknown; verify before retrying";

/// Session options applied on every new connection after login. They ensure
/// deterministic ANSI behaviour, query plans (`ARITHABORT`), and row-count
/// reporting (`NOCOUNT OFF`) regardless of server-wide `user options`.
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
set nocount off
set numeric_roundabort off
set quoted_identifier on
set textsize 2147483647
set transaction isolation level read committed
set xact_abort off";

/// The single column SQL Server splits a FOR JSON / FOR XML result into;
/// its chunks are joined back into one cell up to the configured cap.
const JSON_COLUMN_ID: &str = "JSON_F52E2B61-18A1-11d1-B105-00805F49916B";
const XML_COLUMN_ID: &str = "XML_F52E2B61-18A1-11d1-B105-00805F49916B";

type MssqlClient = Client<OneFlight<Compat<TcpStream>>>;

/// Connection settings parsed from a SQL Server DSN, excluding credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MssqlSettings {
    pub host: String,
    /// The port, 1433 when the DSN names none; None when an instance name
    /// is resolved through SQL Browser.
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
    /// server certificate is accepted without validation. Login-only encryption
    /// (`encrypt=false`) skips certificate validation.
    pub fn encryption(&self) -> (EncryptionLevel, bool) {
        if self.encrypt {
            (EncryptionLevel::Required, self.trust_server_certificate)
        } else {
            (EncryptionLevel::Off, true)
        }
    }

    /// Human-readable server target for connect timeout messages.
    pub fn target(&self) -> String {
        match (&self.instance_name, self.port) {
            (Some(instance), None) => format!("{}\\{instance}", self.host),
            (_, port) => format!("{}:{}", self.host, port.unwrap_or(DEFAULT_PORT)),
        }
    }
}

/// Extracts SQL Server connection settings from a parsed DSN.
pub fn mssql_settings(parts: &DsnParts) -> MssqlSettings {
    let given = |k: &str| parts.options.get(k).map(String::as_str);
    // Take the first option that was present, even empty, once either is
    // non-empty; an empty instance or app name then falls back to default.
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

/// Parses SQL Server boolean DSN options: true, 1, yes and strict are true;
/// any other non-absent value is false; absent uses `fallback`.
fn option_bool(value: Option<&str>, fallback: bool) -> bool {
    match value.map(str::to_lowercase).as_deref() {
        None => fallback,
        Some("true" | "1" | "yes" | "strict") => true,
        Some(_) => false,
    }
}

/// Builds the tiberius `Config` for the parsed settings and credentials.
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
    // Enforce db-mcp's full-operation deadline (and TDS Attention cancel)
    // explicitly instead of tiberius's per-round-trip command timeout.
    config.command_timeout(None);
    // Decode malformed UTF-16 lossily instead of aborting the read.
    config.lossy_utf16_decoding(true);
    config
}

/// A pooled connection.
struct Connection {
    client: MssqlClient,
    /// Set once the connection has been checked out. Subsequent checkouts run
    /// `SELECT 1;` to drop stale idle connections before running user SQL.
    handed_out: bool,
}

/// End-to-end deadline shared across pool acquisition, statement start,
/// streaming, and transaction steps of a single operation.
#[derive(Debug, Clone, Copy)]
struct Deadline {
    limit: Duration,
    at: Option<TokioInstant>,
}

impl Deadline {
    fn new(limit: Duration) -> Self {
        let now = TokioInstant::now();
        Self {
            limit,
            at: now.checked_add(limit),
        }
    }

    fn expired(&self) -> bool {
        self.at.is_some_and(|at| TokioInstant::now() >= at)
    }
}

/// Result of racing an async operation against a [`Deadline`] and
/// [`CancellationToken`].
enum Race<T> {
    Done(T),
    TimedOut,
    Cancelled,
}

/// Runs `fut` bounded by `deadline` and `cancel`. Cancellation takes priority.
async fn race<T>(
    deadline: Deadline,
    cancel: &CancellationToken,
    fut: impl Future<Output = T>,
) -> Race<T> {
    if cancel.is_cancelled() {
        return Race::Cancelled;
    }
    if deadline.expired() {
        return Race::TimedOut;
    }
    tokio::pin!(fut);
    let cancelled = cancel.cancelled();
    tokio::pin!(cancelled);
    match deadline.at {
        Some(at) => {
            let sleep = tokio::time::sleep_until(at);
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                () = &mut cancelled => Race::Cancelled,
                () = &mut sleep => Race::TimedOut,
                value = &mut fut => {
                    if cancel.is_cancelled() {
                        Race::Cancelled
                    } else {
                        Race::Done(value)
                    }
                }
            }
        }
        None => {
            tokio::select! {
                biased;
                () = &mut cancelled => Race::Cancelled,
                value = &mut fut => {
                    if cancel.is_cancelled() {
                        Race::Cancelled
                    } else {
                        Race::Done(value)
                    }
                }
            }
        }
    }
}

/// How a streaming request ended when it did not fail.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The whole response was read cleanly.
    Complete,
    /// A cap was hit and the rest of the response was left unread.
    Stopped,
}

/// How a driver operation failed.
#[derive(Debug)]
enum Failed {
    /// The operation's deadline elapsed.
    TimedOut,
    /// The caller's cancellation token fired.
    Cancelled,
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
    /// Builds the pool and opens one connection, so a bad DSN or unreachable
    /// server fails immediately.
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
        let mut conn = adapter
            .pool
            .get(|| async {
                Ok(Connection {
                    client: adapter.connect().await?,
                    handed_out: false,
                })
            })
            .await?;
        conn.handed_out = true;
        conn.release();
        Ok(adapter)
    }

    /// Opens a fresh connection: TCP (through SQL Browser for a named
    /// instance), login, and session options, within [`CONNECT_TIMEOUT`].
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

    /// Connects within both [`CONNECT_TIMEOUT`] and the operation's `deadline`
    /// and `cancel` token.
    async fn connect_within(
        &self,
        deadline: Deadline,
        cancel: &CancellationToken,
    ) -> Result<MssqlClient> {
        match race(deadline, cancel, self.connect()).await {
            Race::Done(res) => res,
            Race::TimedOut => Err(timeout_error(deadline.limit)),
            Race::Cancelled => Err(cancelled_error()),
        }
    }

    /// Acquires a pooled connection within `deadline` and `cancel`. Idle
    /// connections are validated with `SELECT 1;`; broken ones are dropped and
    /// replaced without leaving the deadline unbounded.
    async fn client_within(
        &self,
        deadline: Deadline,
        cancel: &CancellationToken,
    ) -> Result<Pooled<'_, Connection>> {
        loop {
            let mut conn = match race(
                deadline,
                cancel,
                self.pool.get(|| async {
                    Ok(Connection {
                        client: self.connect().await?,
                        handed_out: false,
                    })
                }),
            )
            .await
            {
                Race::Done(res) => res?,
                Race::TimedOut => return Err(timeout_error(deadline.limit)),
                Race::Cancelled => return Err(cancelled_error()),
            };
            let reused = std::mem::replace(&mut conn.handed_out, true);
            if !reused {
                return Ok(conn);
            }
            match still_works(&mut conn.client, deadline, cancel).await {
                Ok(()) => return Ok(conn),
                Err(Failed::Driver(_)) => continue,
                Err(Failed::TimedOut) => {
                    let _ = cancel_query(&mut conn.client).await;
                    return Err(timeout_error(deadline.limit));
                }
                Err(Failed::Cancelled) => {
                    let _ = cancel_query(&mut conn.client).await;
                    return Err(cancelled_error());
                }
            }
        }
    }

    /// Releases a connection after a read only when its wire state is known
    /// clean; stopped, timed-out, cancelled, or transport-errored connections
    /// are cancelled on the server and dropped rather than returned dirty.
    async fn settle_read(
        &self,
        mut conn: Pooled<'_, Connection>,
        ended: std::result::Result<Ended, Failed>,
        timeout: Duration,
    ) -> Result<()> {
        match ended {
            Ok(Ended::Complete) => {
                conn.release();
                Ok(())
            }
            Ok(Ended::Stopped) => {
                let _ = cancel_query(&mut conn.client).await;
                Ok(())
            }
            Err(Failed::TimedOut) => {
                let _ = cancel_query(&mut conn.client).await;
                Err(timeout_error(timeout))
            }
            Err(Failed::Cancelled) => {
                let _ = cancel_query(&mut conn.client).await;
                Err(cancelled_error())
            }
            Err(Failed::Driver(err)) => {
                // tiberius emits Error::Server only after reaching EOF on the
                // TDS response, so a non-transactional connection stays in step.
                if matches!(err, tiberius::error::Error::Server(_)) {
                    conn.release();
                }
                Err(mssql_error(err))
            }
        }
    }

    /// Streams a read query into `collector` within `deadline` and `cancel`.
    async fn query_rows_with(
        &self,
        sql: &str,
        params: &[&str],
        mut collector: RowCollector,
        deadline: Deadline,
        cancel: &CancellationToken,
    ) -> Result<QueryResult> {
        let mut conn = self.client_within(deadline, cancel).await?;
        let chunk_cap = chunk_cap_for(self.cfg.max_cell_bytes, self.cfg.max_result_bytes);
        let mut truncations = Vec::new();
        let ended = match start(&mut conn.client, sql, params, deadline, cancel).await {
            Ok(stream) => {
                consume_stream(
                    query_stream_items(stream),
                    deadline,
                    cancel,
                    &mut collector,
                    chunk_cap,
                    false,
                    &mut truncations,
                )
                .await
            }
            Err(err) => Err(err),
        };
        self.settle_read(conn, ended, deadline.limit).await?;
        let mut result = collector.finish();
        apply_chunk_truncations(&mut result, truncations, self.cfg.max_cell_bytes);
        Ok(result)
    }

    /// Runs a catalog query with the adapter's default caps and timeout.
    async fn query_rows(&self, sql: &str, params: &[&str]) -> Result<QueryResult> {
        let deadline = Deadline::new(self.cfg.timeout);
        let cancel = CancellationToken::new();
        self.query_rows_with(sql, params, RowCollector::new(&self.cfg), deadline, &cancel)
            .await
    }

    /// Runs catalog queries in order under one shared deadline; a failing one
    /// fails the whole call, prefixed with its section key.
    async fn sections_within(
        &self,
        sections: Vec<CatalogSection>,
        deadline: Deadline,
    ) -> Result<SectionResult> {
        let cancel = CancellationToken::new();
        let mut out = Vec::with_capacity(sections.len());
        for s in sections {
            let args: Vec<&str> = s.args.iter().map(String::as_str).collect();
            match self
                .query_rows_with(&s.q, &args, RowCollector::new(&self.cfg), deadline, &cancel)
                .await
            {
                Ok(result) => out.push((s.key.to_owned(), result)),
                Err(err) => bail!("{}: {}", s.key, error_message(&err)),
            }
        }
        Ok(SectionResult(out))
    }

    /// Resolves an unqualified table/view name to its single visible schema,
    /// returning `None` when not found or an ambiguity error when multiple
    /// schemas match.
    async fn resolve_schema(&self, table: &str, deadline: Deadline) -> Result<Option<String>> {
        let (q, args) = resolve_schema_query(table);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let cancel = CancellationToken::new();
        // Enough rows to list ambiguous candidate schemas even if DB_MAX_ROWS=1.
        let result = self
            .query_rows_with(
                &q,
                &args,
                RowCollector::with_caps(20, 0, 0),
                deadline,
                &cancel,
            )
            .await
            .map_err(|err| anyhow!("columns: {}", error_message(&err)))?;
        pick_schema(table, &result.rows)
    }

    /// Drain OUTPUT before reading the statement count and deciding to commit.
    async fn execute_write(
        &self,
        sql: &str,
        plan: &StatementPlan,
        options: &ExecutionOptions,
    ) -> Result<QueryResult> {
        let deadline = Deadline::new(self.cfg.timeout);
        let mut conn = self.client_within(deadline, &options.cancel).await?;
        let mut ops = DmlWriteTx {
            client: &mut conn.client,
            sql,
            plan,
            collector: Some(RowCollector::for_query(&self.cfg, options)),
            deadline,
            cancel: &options.cancel,
            chunk_cap: chunk_cap_for(self.cfg.max_cell_bytes, self.cfg.max_result_bytes),
            max_cell_bytes: self.cfg.max_cell_bytes,
        };
        let outcome = run_write_tx(deadline, options, &mut ops).await;
        if outcome.release_conn {
            conn.release();
        }
        outcome.result
    }
}

/// Validates statement plan and options before touching the pool or database.
fn preflight_execute(plan: &StatementPlan, options: &ExecutionOptions) -> Result<()> {
    if options.cancel.is_cancelled() {
        return Err(cancelled_error());
    }
    if !plan.writes {
        if options.guarded() {
            bail!("rows affected guards require a write");
        }
        return Ok(());
    }
    if options.guarded() && plan.has_secondary_write {
        bail!("cannot verify rows affected by a nested write; refusing to commit");
    }
    Ok(())
}

#[async_trait::async_trait]
impl DbAdapter for MssqlAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn execute(
        &self,
        sql: &str,
        plan: &StatementPlan,
        options: &ExecutionOptions,
    ) -> Result<QueryResult> {
        preflight_execute(plan, options)?;
        if !plan.writes {
            let deadline = Deadline::new(self.cfg.timeout);
            let collector = RowCollector::for_query(&self.cfg, options);
            return self
                .query_rows_with(sql, &[], collector, deadline, &options.cancel)
                .await;
        }
        self.execute_write(sql, plan, options).await
    }

    async fn list_schemas(&self) -> Result<QueryResult> {
        self.query_rows(LIST_SCHEMAS, &[]).await
    }

    async fn relationships(&self) -> Result<QueryResult> {
        self.query_rows(&relationships_query(), &[]).await
    }

    async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
        let (q, args) = list_tables_query(schema);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.query_rows(&q, &args).await
    }

    async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
        let deadline = Deadline::new(self.cfg.timeout);
        let trimmed_schema = schema.trim();
        let resolved_schema = if trimmed_schema.is_empty() {
            match self.resolve_schema(table, deadline).await? {
                Some(found) => found,
                None => return Ok(empty_describe_sections()),
            }
        } else {
            trimmed_schema.to_owned()
        };
        self.sections_within(ms_describe(table, &resolved_schema), deadline)
            .await
    }

    async fn search_schema(
        &self,
        pattern: &str,
        kind: &str,
        schema: &str,
    ) -> Result<SectionResult> {
        let deadline = Deadline::new(self.cfg.timeout);
        self.sections_within(ms_search(pattern, kind, schema), deadline)
            .await
    }

    /// SHOWPLAN_ALL is sticky session state: a connection left in plan mode
    /// would hand plans instead of data to whoever borrows it next. So it
    /// runs on a dedicated connection under one full deadline, always closed.
    async fn explain(&self, sql: &str) -> Result<QueryResult> {
        let deadline = Deadline::new(self.cfg.timeout);
        let cancel = CancellationToken::new();
        let mut client = self.connect_within(deadline, &cancel).await?;
        let mut collector = RowCollector::new(&self.cfg);
        let chunk_cap = chunk_cap_for(self.cfg.max_cell_bytes, self.cfg.max_result_bytes);
        let mut truncations = Vec::new();
        let outcome = explain_on(
            &mut client,
            sql,
            deadline,
            &cancel,
            &mut collector,
            chunk_cap,
            &mut truncations,
        )
        .await;
        match outcome {
            Ok(Ended::Complete) => {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, client.close()).await;
                let mut result = collector.finish();
                apply_chunk_truncations(&mut result, truncations, self.cfg.max_cell_bytes);
                Ok(result)
            }
            Ok(Ended::Stopped) => {
                let _ = cancel_query(&mut client).await;
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, client.close()).await;
                let mut result = collector.finish();
                apply_chunk_truncations(&mut result, truncations, self.cfg.max_cell_bytes);
                Ok(result)
            }
            Err(Failed::TimedOut) => {
                let _ = cancel_query(&mut client).await;
                Err(timeout_error(deadline.limit))
            }
            Err(Failed::Cancelled) => {
                let _ = cancel_query(&mut client).await;
                Err(cancelled_error())
            }
            Err(Failed::Driver(err)) => {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, client.close()).await;
                Err(mssql_error(err))
            }
        }
    }

    async fn probe(&self) -> Result<String> {
        let result = self.query_rows("SELECT @@VERSION AS version", &[]).await?;
        let version = match result.rows.first().and_then(|row| row.get("version")) {
            None | Some(Value::Null) => "sqlserver".to_owned(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        Ok(version.lines().next().unwrap_or_default().trim().to_owned())
    }

    async fn close(&self) {
        self.pool.close();
    }
}

// --- transactional write state machine --------------------------------------

/// Outcome of [`run_write_tx`]: the result to return and whether the underlying
/// connection is provably clean and safe to release back to the pool.
struct WriteOutcome {
    result: Result<QueryResult>,
    release_conn: bool,
}

/// Connection operations driving [`run_write_tx`], abstracted so every
/// transaction transition can be unit-tested without a live SQL Server.
trait WriteTxOps {
    async fn begin(&mut self) -> tiberius::Result<()>;
    async fn exec(&mut self) -> std::result::Result<(Option<u64>, QueryResult), Failed>;
    async fn commit(&mut self) -> tiberius::Result<()>;
    async fn rollback(&mut self) -> bool;
    async fn cancel_in_flight(&mut self) -> bool;
}

struct DmlWriteTx<'a> {
    client: &'a mut MssqlClient,
    sql: &'a str,
    plan: &'a StatementPlan,
    collector: Option<RowCollector>,
    deadline: Deadline,
    cancel: &'a CancellationToken,
    chunk_cap: usize,
    max_cell_bytes: usize,
}

impl WriteTxOps for DmlWriteTx<'_> {
    async fn begin(&mut self) -> tiberius::Result<()> {
        self.client.begin_transaction().await
    }

    async fn exec(&mut self) -> std::result::Result<(Option<u64>, QueryResult), Failed> {
        let mut collector = self.collector.take().expect("exec runs once");
        let mut truncations = Vec::new();
        // DONE tokens can include trigger counts or turn a missing count into
        // zero. Ask SQL Server for the direct count in the very same batch.
        // Start a new line in case the supplied SQL ends in a line comment.
        let mut count = WriteCount::new();
        let batch = format!("{}\n;SELECT ROWCOUNT_BIG() AS [{}]", self.sql, count.alias);
        let stream = start(self.client, &batch, &[], self.deadline, self.cancel).await?;
        let output = query_stream_items(stream).filter_map(|item| {
            std::future::ready(item.map(|item| count.extract(item)).transpose())
        });
        let ended = consume_stream(
            output,
            self.deadline,
            self.cancel,
            &mut collector,
            self.chunk_cap,
            true,
            &mut truncations,
        )
        .await?;
        match ended {
            Ended::Complete => {
                let affected = count.affected.filter(|_| !self.plan.has_secondary_write);
                if !self.plan.returns_rows {
                    return Ok((affected, affected_result(affected)));
                }
                let mut result = collector.finish();
                result.rows_affected = affected;
                apply_chunk_truncations(&mut result, truncations, self.max_cell_bytes);
                Ok((affected, result))
            }
            Ended::Stopped => Err(Failed::Driver(tiberius::error::Error::Protocol(
                "OUTPUT write stream stopped before completion".into(),
            ))),
        }
    }

    async fn commit(&mut self) -> tiberius::Result<()> {
        self.client.commit_transaction().await
    }

    async fn rollback(&mut self) -> bool {
        rollback_transaction(self.client).await
    }

    async fn cancel_in_flight(&mut self) -> bool {
        cancel_query(self.client).await
    }
}

/// Executes a write inside an explicit transaction with full deadline,
/// cancellation, row-guard, rollback, and unknown-commit-outcome handling.
async fn run_write_tx<T: WriteTxOps>(
    deadline: Deadline,
    options: &ExecutionOptions,
    ops: &mut T,
) -> WriteOutcome {
    if options.cancel.is_cancelled() {
        return WriteOutcome {
            result: Err(cancelled_error()),
            release_conn: true,
        };
    }

    // 1. Begin explicit transaction.
    match race(deadline, &options.cancel, ops.begin()).await {
        Race::Done(Ok(())) => {}
        Race::Done(Err(err)) => {
            return WriteOutcome {
                result: Err(mssql_error(err)),
                release_conn: false,
            };
        }
        Race::TimedOut => {
            let _ = ops.cancel_in_flight().await;
            return WriteOutcome {
                result: Err(timeout_error(deadline.limit)),
                release_conn: false,
            };
        }
        Race::Cancelled => {
            let _ = ops.cancel_in_flight().await;
            return WriteOutcome {
                result: Err(cancelled_error()),
                release_conn: false,
            };
        }
    }

    // 2. Execute the write inside the open transaction.
    let (affected, query_result) = match race(deadline, &options.cancel, ops.exec()).await {
        Race::Done(Ok(pair)) => pair,
        Race::Done(Err(Failed::Driver(err))) => {
            let release = matches!(err, tiberius::error::Error::Server(_)) && ops.rollback().await;
            return WriteOutcome {
                result: Err(mssql_error(err)),
                release_conn: release,
            };
        }
        Race::Done(Err(Failed::TimedOut)) | Race::TimedOut => {
            let _ = ops.cancel_in_flight().await;
            // Dropping the connection closes the TCP socket and SQL Server
            // rolls back the uncommitted transaction.
            return WriteOutcome {
                result: Err(timeout_error(deadline.limit)),
                release_conn: false,
            };
        }
        Race::Done(Err(Failed::Cancelled)) | Race::Cancelled => {
            let _ = ops.cancel_in_flight().await;
            return WriteOutcome {
                result: Err(anyhow!("cancelled; the transaction was not committed")),
                release_conn: false,
            };
        }
    };

    // 3. Verify cancellation, row guards, and deadline BEFORE sending COMMIT.
    if let Err(err) = options.check_affected(affected) {
        let release = ops.rollback().await;
        return WriteOutcome {
            result: Err(err),
            release_conn: release,
        };
    }
    if deadline.expired() {
        let release = ops.rollback().await;
        return WriteOutcome {
            result: Err(timeout_error(deadline.limit)),
            release_conn: release,
        };
    }

    // 4. Commit the transaction. Once COMMIT is in flight, any transport,
    // timeout, cancellation, or fatal server error leaves durability unknown.
    match race(deadline, &options.cancel, ops.commit()).await {
        Race::Done(Ok(())) => {
            if options.cancel.is_cancelled() {
                return WriteOutcome {
                    result: Err(anyhow!("{OUTCOME_UNKNOWN}: cancelled during commit")),
                    release_conn: false,
                };
            }
            WriteOutcome {
                result: Ok(query_result),
                release_conn: true,
            }
        }
        Race::Done(Err(err)) => WriteOutcome {
            result: Err(anyhow!("{OUTCOME_UNKNOWN}: {}", mssql_error(err))),
            release_conn: false,
        },
        Race::TimedOut => WriteOutcome {
            result: Err(anyhow!(
                "{OUTCOME_UNKNOWN}: {}",
                timeout_error(deadline.limit)
            )),
            release_conn: false,
        },
        Race::Cancelled => WriteOutcome {
            result: Err(anyhow!("{OUTCOME_UNKNOWN}: cancelled during commit")),
            release_conn: false,
        },
    }
}

/// Strip the private final result set before applying any display limits.
struct WriteCount {
    alias: String,
    reading: bool,
    affected: Option<u64>,
}

impl WriteCount {
    fn new() -> Self {
        Self {
            alias: format!("db_mcp_count_{}", uuid::Uuid::new_v4().simple()),
            reading: false,
            affected: None,
        }
    }

    fn extract<R: StreamRow>(&mut self, item: StreamItem<R>) -> Option<StreamItem<R>> {
        match item {
            StreamItem::Metadata(names)
                if names.as_slice() == std::slice::from_ref(&self.alias) =>
            {
                self.reading = true;
                None
            }
            StreamItem::Row(row) if self.reading => {
                self.affected = match row.into_cells().next() {
                    Some(ColumnData::I64(Some(n))) => u64::try_from(n).ok(),
                    _ => None,
                };
                None
            }
            other => Some(other),
        }
    }
}

/// Rolls back the active transaction within [`CANCEL_TIMEOUT`]. Returns `true`
/// only when rollback was cleanly acknowledged, meaning the connection has no
/// open transaction and is safe to reuse.
async fn rollback_transaction(client: &mut MssqlClient) -> bool {
    matches!(
        tokio::time::timeout(CANCEL_TIMEOUT, client.rollback_transaction()).await,
        Ok(Ok(()))
    )
}

// --- streaming and explain --------------------------------------------------

/// Checks that a reused pooled connection still answers `SELECT 1;`.
async fn still_works(
    client: &mut MssqlClient,
    deadline: Deadline,
    cancel: &CancellationToken,
) -> std::result::Result<(), Failed> {
    let check = async { client.simple_query("SELECT 1;").await?.into_results().await };
    match race(deadline, cancel, check).await {
        Race::Done(Ok(_)) => Ok(()),
        Race::Done(Err(err)) => Err(Failed::Driver(err)),
        Race::TimedOut => Err(Failed::TimedOut),
        Race::Cancelled => Err(Failed::Cancelled),
    }
}

/// Sends a statement: a plain T-SQL batch without parameters, or
/// `sp_executesql` with parameters. Resolves once the first result set (or end
/// of response) has arrived, bounded by `deadline` and `cancel`.
async fn start<'a>(
    client: &'a mut MssqlClient,
    sql: &'a str,
    params: &'a [&'a str],
    deadline: Deadline,
    cancel: &CancellationToken,
) -> std::result::Result<QueryStream<'a>, Failed> {
    let args: Vec<&dyn ToSql> = params.iter().map(|p| p as &dyn ToSql).collect();
    let sending = async {
        if args.is_empty() {
            client.simple_query(sql).await
        } else {
            client.query(sql, &args).await
        }
    };
    match race(deadline, cancel, sending).await {
        Race::Done(Ok(stream)) => Ok(stream),
        Race::Done(Err(err)) => Err(Failed::Driver(err)),
        Race::TimedOut => Err(Failed::TimedOut),
        Race::Cancelled => Err(Failed::Cancelled),
    }
}

/// Row abstraction so [`consume_stream`] and [`consume_explain_stream`] can be
/// unit-tested directly without fabricating private `tiberius::Row` internals
/// and without allocating when discarding excess rows during drain.
trait StreamRow {
    fn into_cells(self) -> impl Iterator<Item = ColumnData<'static>>;
}

impl StreamRow for tiberius::Row {
    fn into_cells(self) -> impl Iterator<Item = ColumnData<'static>> {
        self.into_iter()
    }
}

enum StreamItem<R> {
    Metadata(Vec<String>),
    Row(R),
}

fn query_stream_items(
    stream: QueryStream<'_>,
) -> impl Stream<Item = tiberius::Result<StreamItem<tiberius::Row>>> + Unpin + '_ {
    stream.map(|item| {
        item.map(|qi| match qi {
            QueryItem::Metadata(meta) => StreamItem::Metadata(column_names(&meta)),
            QueryItem::Row(row) => StreamItem::Row(row),
        })
    })
}

/// Pulls items from `stream` under a shared `deadline` and `cancel` token.
async fn next_item<S, R>(
    stream: &mut S,
    deadline: Deadline,
    cancel: &CancellationToken,
) -> std::result::Result<Option<StreamItem<R>>, Failed>
where
    S: Stream<Item = tiberius::Result<StreamItem<R>>> + Unpin,
{
    match race(deadline, cancel, stream.try_next()).await {
        Race::Done(Ok(item)) => Ok(item),
        Race::Done(Err(err)) => Err(Failed::Driver(err)),
        Race::TimedOut => Err(Failed::TimedOut),
        Race::Cancelled => Err(Failed::Cancelled),
    }
}

/// Consumes a stream of metadata and rows into `collector`.
async fn consume_stream<S, R>(
    mut stream: S,
    deadline: Deadline,
    cancel: &CancellationToken,
    collector: &mut RowCollector,
    chunk_cap: usize,
    drain_all: bool,
    truncations: &mut Vec<ChunkTruncation>,
) -> std::result::Result<Ended, Failed>
where
    S: Stream<Item = tiberius::Result<StreamItem<R>>> + Unpin,
    R: StreamRow,
{
    let mut sets = ResultSets::new(chunk_cap);
    let mut rows_added = 0usize;

    while let Some(item) = next_item(&mut stream, deadline, cancel).await? {
        match item {
            StreamItem::Metadata(raw_names) => {
                if !collector.done() {
                    if let Some(finished) = sets.finish(false) {
                        let kept = collector.add(&finished.row);
                        if kept {
                            if let Some(trunc) = finished.truncation {
                                truncations.push(trunc.at_row(rows_added));
                            }
                            rows_added += 1;
                        } else if !drain_all {
                            return Ok(Ended::Stopped);
                        }
                    }
                } else {
                    sets.discard_chunks();
                }

                if !collector.done() {
                    collector.set_columns(sets.start(raw_names));
                }
            }
            StreamItem::Row(row) => {
                if collector.done() {
                    // Draining an OUTPUT write past its row/byte cap: drop excess rows.
                    continue;
                }
                match sets.push_row(row.into_cells()) {
                    RowStep::Buffering => {}
                    RowStep::ChunkOverflowed => {
                        if !drain_all {
                            if let Some(finished) = sets.finish(true)
                                && collector.add(&finished.row)
                                && let Some(trunc) = finished.truncation
                            {
                                truncations.push(trunc.at_row(rows_added));
                            }
                            return Ok(Ended::Stopped);
                        }
                    }
                    RowStep::Row(raw) => {
                        if collector.add(&raw) {
                            rows_added += 1;
                        } else if !drain_all {
                            return Ok(Ended::Stopped);
                        }
                    }
                }
            }
        }
    }

    if !collector.done()
        && let Some(finished) = sets.finish(false)
        && collector.add(&finished.row)
        && let Some(trunc) = finished.truncation
    {
        truncations.push(trunc.at_row(rows_added));
    }

    Ok(Ended::Complete)
}

/// Runs `SET SHOWPLAN_ALL ON` followed by `sql` on a dedicated connection,
/// capturing the first non-empty-column result set under one shared deadline.
async fn explain_on(
    client: &mut MssqlClient,
    sql: &str,
    deadline: Deadline,
    cancel: &CancellationToken,
    collector: &mut RowCollector,
    chunk_cap: usize,
    truncations: &mut Vec<ChunkTruncation>,
) -> std::result::Result<Ended, Failed> {
    // SET SHOWPLAN statements must run alone in a plain batch: through
    // sp_executesql the plan mode would not apply and the statement would run.
    let set_showplan = async {
        client
            .simple_query("SET SHOWPLAN_ALL ON")
            .await?
            .into_results()
            .await
    };
    match race(deadline, cancel, set_showplan).await {
        Race::Done(Ok(_)) => {}
        Race::Done(Err(err)) => return Err(Failed::Driver(err)),
        Race::TimedOut => return Err(Failed::TimedOut),
        Race::Cancelled => return Err(Failed::Cancelled),
    }

    let stream = start(client, sql, &[], deadline, cancel).await?;
    consume_explain_stream(
        query_stream_items(stream),
        deadline,
        cancel,
        collector,
        chunk_cap,
        truncations,
    )
    .await
}

/// Consumes only the first result set that has columns from an explain stream,
/// bounded by `deadline`, `cancel`, and `collector`'s caps.
async fn consume_explain_stream<S, R>(
    mut stream: S,
    deadline: Deadline,
    cancel: &CancellationToken,
    collector: &mut RowCollector,
    chunk_cap: usize,
    truncations: &mut Vec<ChunkTruncation>,
) -> std::result::Result<Ended, Failed>
where
    S: Stream<Item = tiberius::Result<StreamItem<R>>> + Unpin,
    R: StreamRow,
{
    let mut sets = ResultSets::new(chunk_cap);
    let mut in_first = false;
    let mut seen_first = false;
    let mut rows_added = 0usize;

    while let Some(item) = next_item(&mut stream, deadline, cancel).await? {
        match item {
            StreamItem::Metadata(raw_names) => {
                if in_first {
                    if !collector.done()
                        && let Some(finished) = sets.finish(false)
                        && collector.add(&finished.row)
                        && let Some(trunc) = finished.truncation
                    {
                        truncations.push(trunc.at_row(rows_added));
                    }
                    // Only the first columned result set is the plan.
                    return Ok(Ended::Stopped);
                }
                let columns = sets.start(raw_names);
                in_first = !seen_first && !columns.is_empty();
                if in_first {
                    seen_first = true;
                    collector.set_columns(columns);
                }
            }
            StreamItem::Row(row) => {
                if !in_first {
                    continue;
                }
                if collector.done() {
                    return Ok(Ended::Stopped);
                }
                match sets.push_row(row.into_cells()) {
                    RowStep::Buffering => {}
                    RowStep::ChunkOverflowed => {
                        if let Some(finished) = sets.finish(true)
                            && collector.add(&finished.row)
                            && let Some(trunc) = finished.truncation
                        {
                            truncations.push(trunc.at_row(rows_added));
                        }
                        return Ok(Ended::Stopped);
                    }
                    RowStep::Row(raw) => {
                        if collector.add(&raw) {
                            rows_added += 1;
                        } else {
                            return Ok(Ended::Stopped);
                        }
                    }
                }
            }
        }
    }

    if in_first
        && !collector.done()
        && let Some(finished) = sets.finish(false)
        && collector.add(&finished.row)
        && let Some(trunc) = finished.truncation
    {
        truncations.push(trunc.at_row(rows_added));
    }

    Ok(Ended::Complete)
}

/// Sends a TDS Attention for the request in flight and waits up to
/// [`CANCEL_TIMEOUT`] for acknowledgement.
async fn cancel_query(client: &mut MssqlClient) -> bool {
    matches!(
        tokio::time::timeout(CANCEL_TIMEOUT, client.cancel_query()).await,
        Ok(Ok(()))
    )
}

fn column_names(meta: &tiberius::ResultMetadata) -> Vec<String> {
    meta.columns().iter().map(|c| c.name().to_owned()).collect()
}

// --- result sets and bounded chunked FOR JSON / FOR XML ---------------------

/// Byte limit for buffering a chunked `FOR JSON` / `FOR XML` column.
fn chunk_cap_for(max_cell_bytes: usize, max_result_bytes: usize) -> usize {
    match (max_cell_bytes, max_result_bytes) {
        (0, 0) => MAX_CHUNKED_BYTES,
        (cell, 0) => cell,
        (0, result) => result,
        (cell, result) => cell.min(result),
    }
}

/// Pending truncation marker for a chunked `FOR JSON` / `FOR XML` cell whose
/// allocation was capped before normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkTruncation {
    row_index: usize,
    column: String,
    marker: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingChunkTruncation {
    column: String,
    marker: String,
}

impl PendingChunkTruncation {
    fn at_row(self, row_index: usize) -> ChunkTruncation {
        ChunkTruncation {
            row_index,
            column: self.column,
            marker: self.marker,
        }
    }
}

/// Applies truncation markers to capped `FOR JSON` / `FOR XML` cells after
/// `RowCollector::finish()`, avoiding double-truncation by `normalize()` while
/// matching `RowCollector`'s `cell limit` / `byte limit` metadata.
fn apply_chunk_truncations(
    result: &mut QueryResult,
    truncations: Vec<ChunkTruncation>,
    max_cell_bytes: usize,
) {
    for trunc in truncations {
        if let Some(Value::String(text)) = result
            .rows
            .get_mut(trunc.row_index)
            .and_then(|row| row.get_mut(&trunc.column))
        {
            text.push_str(&trunc.marker);
            if result.truncated.is_none() {
                result.truncated = Some(true);
                result.truncated_reason = Some(
                    if max_cell_bytes > 0 {
                        "cell limit"
                    } else {
                        "byte limit"
                    }
                    .to_owned(),
                );
            }
        }
    }
}

#[derive(Debug)]
struct ChunkBuffer {
    text: String,
    limit: usize,
    total_bytes: usize,
    overflowed: bool,
}

impl ChunkBuffer {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            total_bytes: 0,
            overflowed: false,
        }
    }

    /// Appends `chunk` up to `self.limit` UTF-8 bytes without splitting a
    /// character. Returns `false` once the limit has been exceeded.
    fn push(&mut self, chunk: &str) -> bool {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.overflowed {
            return false;
        }
        let remaining = self.limit.saturating_sub(self.text.len());
        if chunk.len() <= remaining {
            self.text.push_str(chunk);
            true
        } else {
            self.text.push_str(truncate_utf8(chunk, remaining));
            self.overflowed = true;
            false
        }
    }
}

#[derive(Debug, PartialEq)]
enum RowStep {
    /// Still accumulating chunks for a `FOR JSON` / `FOR XML` result.
    Buffering,
    /// A chunk crossed the chunked-allocation limit.
    ChunkOverflowed,
    /// A complete ordinary row.
    Row(RawRow),
}

#[derive(Debug, PartialEq)]
struct FinishedChunk {
    row: RawRow,
    truncation: Option<PendingChunkTruncation>,
}

/// Turns a stream's result sets into rows with unique column names and bounded
/// `FOR JSON` / `FOR XML` chunk reassembly.
#[derive(Debug)]
struct ResultSets {
    /// The current result set's unique column names, in projection order.
    names: Vec<String>,
    /// Bounded buffer for a `FOR JSON` / `FOR XML` result set.
    chunks: Option<ChunkBuffer>,
    /// Maximum UTF-8 bytes buffered in `chunks`.
    chunk_cap: usize,
}

impl ResultSets {
    fn new(chunk_cap: usize) -> Self {
        Self {
            names: Vec::new(),
            chunks: None,
            chunk_cap,
        }
    }

    /// Begins a new result set, returning its deduplicated column names in
    /// projection order.
    fn start(&mut self, raw_names: Vec<String>) -> Vec<String> {
        let chunked = matches!(
            raw_names.as_slice(),
            [only] if only == JSON_COLUMN_ID || only == XML_COLUMN_ID
        );
        let unique = unique_column_names(&raw_names);
        self.chunks = chunked.then(|| ChunkBuffer::new(self.chunk_cap));
        self.names = unique.clone();
        unique
    }

    fn discard_chunks(&mut self) {
        self.chunks = None;
    }

    /// Processes one streamed row.
    fn push_row(&mut self, cells: impl IntoIterator<Item = ColumnData<'static>>) -> RowStep {
        let mut cells = cells.into_iter();
        if let Some(chunks) = &mut self.chunks {
            if let Some(Cell::Text(chunk)) = cells.next().map(cell)
                && !chunks.push(&chunk)
            {
                return RowStep::ChunkOverflowed;
            }
            return RowStep::Buffering;
        }
        let pairs = self.names.iter().cloned().zip(cells.map(cell));
        RowStep::Row(pairs.collect())
    }

    /// Finishes the current `FOR JSON` / `FOR XML` result set, if any.
    fn finish(&mut self, stopped_early: bool) -> Option<FinishedChunk> {
        let buf = self.chunks.take()?;
        let name = self.names.first()?.clone();
        let truncation = buf.overflowed.then(|| {
            let marker = if stopped_early {
                format!("... [truncated, at least {} bytes]", buf.total_bytes)
            } else {
                format!("... [truncated, {} bytes total]", buf.total_bytes)
            };
            PendingChunkTruncation {
                column: name.clone(),
                marker,
            }
        });
        Some(FinishedChunk {
            row: RawRow::from([(name, Cell::Text(buf.text))]),
            truncation,
        })
    }
}

// --- errors -----------------------------------------------------------------

/// Formats a SQL Server ERROR token: server message first (preserving leading
/// auth-failure wording for credential invalidation), plus SQL Server error
/// code and 1-based SQL line when safe. Internal server names and stored
/// procedure / trigger names (and lines inside them) are omitted.
fn format_server_error(code: u32, line: u32, procedure: &str, message: &str) -> String {
    let message = message.trim();
    let has_line = line > 0 && procedure.is_empty();
    match (message.is_empty(), code != 0, has_line) {
        (true, true, true) => format!("SQL Server error (SQL Server {code}, line {line})"),
        (true, true, false) => format!("SQL Server error (SQL Server {code})"),
        (true, false, true) => format!("SQL Server error (line {line})"),
        (true, false, false) => "SQL Server error".to_owned(),
        (false, true, true) => format!("{message} (SQL Server {code}, line {line})"),
        (false, true, false) => format!("{message} (SQL Server {code})"),
        (false, false, true) => format!("{message} (line {line})"),
        (false, false, false) => message.to_owned(),
    }
}

fn mssql_error(err: tiberius::error::Error) -> anyhow::Error {
    match err {
        tiberius::error::Error::Server(token) => anyhow!(
            "{}",
            format_server_error(
                token.code(),
                token.line(),
                token.procedure(),
                token.message(),
            )
        ),
        other => anyhow!("{other}"),
    }
}

fn timeout_error(timeout: Duration) -> anyhow::Error {
    let ms = timeout.as_nanos() as f64 / 1e6;
    anyhow!("Timeout: Request failed to complete in {ms}ms")
}

fn cancelled_error() -> anyhow::Error {
    anyhow!("SQL Server request cancelled")
}

// --- values ----------------------------------------------------------------

/// Decodes a SQL Server TDS column value into a [`Cell`]. `DATE`, `TIME`,
/// `DATETIME`, `SMALLDATETIME`, and `DATETIME2` render their exact wall-clock
/// values with no time-zone shift and no `Z`; `DATETIMEOFFSET` renders in UTC
/// with full sub-second precision and `Z`.
pub fn cell(data: ColumnData<'_>) -> Cell {
    fn or_null<T>(value: Option<T>, convert: impl FnOnce(T) -> Cell) -> Cell {
        value.map_or(Cell::Null, convert)
    }
    match data {
        ColumnData::U8(v) => or_null(v, |x| Cell::Number(x.into())),
        ColumnData::I16(v) => or_null(v, |x| Cell::Number(x.into())),
        ColumnData::I32(v) => or_null(v, |x| Cell::Number(x.into())),
        // bigint as exact decimal text so IDs past 2^53 keep every digit.
        ColumnData::I64(v) => or_null(v, |x| Cell::Text(x.to_string())),
        // real as float32 widened to f64.
        ColumnData::F32(v) => or_null(v, |x| Cell::Number(x.into())),
        // float, money and smallmoney.
        ColumnData::F64(v) => or_null(v, Cell::Number),
        ColumnData::Bit(v) => or_null(v, Cell::Bool),
        ColumnData::String(v) => or_null(v, |s| Cell::Text(s.into_owned())),
        ColumnData::Guid(v) => or_null(v, |g| Cell::Text(g.to_string().to_uppercase())),
        // CLR types (geography, geometry, hierarchyid) arrive as their bytes.
        ColumnData::Binary(v) => or_null(v, |b| Cell::Bytes(b.into_owned())),
        // decimal and numeric: nearest double up to 15 significant digits,
        // exact decimal text beyond that.
        ColumnData::Numeric(v) => or_null(v, |n| numeric_cell(n.value(), n.scale())),
        ColumnData::Xml(v) => or_null(v, |x| Cell::Text(x.into_owned().into_string())),
        ColumnData::DateTime(v) => {
            or_null(v, |d| format_datetime(d).map_or(Cell::Null, Cell::Text))
        }
        ColumnData::SmallDateTime(v) => or_null(v, |d| {
            format_smalldatetime(d).map_or(Cell::Null, Cell::Text)
        }),
        ColumnData::Time(v) => or_null(v, |t| format_time(t).map_or(Cell::Null, Cell::Text)),
        ColumnData::Date(v) => or_null(v, |d| {
            naive_date(d).map_or(Cell::Null, |d| Cell::Text(format_date_ymd(d)))
        }),
        ColumnData::DateTime2(v) => or_null(v, |d| {
            format_datetime2(d, "").map_or(Cell::Null, Cell::Text)
        }),
        // MS-TDS stores datetimeoffset's datetime2 already in UTC; the offset
        // only records how the value was written.
        ColumnData::DateTimeOffset(v) => or_null(v, |d| {
            format_datetime2(d.datetime2(), "Z").map_or(Cell::Null, Cell::Text)
        }),
    }
}

fn format_date_ymd(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn naive_date(date: tiberius::time::Date) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(1, 1, 1)?.checked_add_days(Days::new(u64::from(date.days())))
}

/// Formats `HH:MM:SS` plus significant fractional digits (trailing zeros
/// trimmed; decimal point omitted when `frac == 0`).
fn format_hms_frac(total_secs: u64, frac: u64, scale: u8) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs / 60) % 60;
    let seconds = total_secs % 60;
    let mut text = format!("{hours:02}:{minutes:02}:{seconds:02}");
    if frac != 0 && scale > 0 {
        let width = usize::from(scale);
        let digits = format!("{frac:0width$}");
        let trimmed = digits.trim_end_matches('0');
        if !trimmed.is_empty() {
            text.push('.');
            text.push_str(trimmed);
        }
    }
    text
}

fn format_time(time: tiberius::time::Time) -> Option<String> {
    let scale = time.scale();
    if scale > 7 {
        return None;
    }
    let factor = 10u64.pow(u32::from(scale));
    let total_secs = time.increments() / factor;
    if total_secs >= 86_400 {
        return None;
    }
    let frac = time.increments() % factor;
    Some(format_hms_frac(total_secs, frac, scale))
}

fn format_datetime(dt: tiberius::time::DateTime) -> Option<String> {
    // SQL Server datetime stores 1/300s ticks in 0..25_920_000 and rounds each
    // tick to milliseconds (.000, .003, .007, ..., .997).
    if dt.seconds_fragments() >= 25_920_000 {
        return None;
    }
    let ms = (u64::from(dt.seconds_fragments()) * 10 + 1) / 3;
    let base = NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
    let ndt = base
        .checked_add_signed(TimeDelta::try_days(i64::from(dt.days()))?)?
        .checked_add_signed(TimeDelta::try_milliseconds(i64::try_from(ms).ok()?)?)?;
    let total_secs = u64::from(ndt.num_seconds_from_midnight());
    let millis = u64::from(ndt.nanosecond() / 1_000_000);
    Some(format!(
        "{}T{}",
        format_date_ymd(ndt.date()),
        format_hms_frac(total_secs, millis, 3)
    ))
}

fn format_smalldatetime(dt: tiberius::time::SmallDateTime) -> Option<String> {
    // SQL Server smalldatetime stores minutes since midnight in 0..1440.
    if dt.seconds_fragments() >= 1440 {
        return None;
    }
    let base = NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
    let ndt = base
        .checked_add_signed(TimeDelta::try_days(i64::from(dt.days()))?)?
        .checked_add_signed(TimeDelta::try_minutes(i64::from(dt.seconds_fragments()))?)?;
    Some(format!(
        "{}T{:02}:{:02}:{:02}",
        format_date_ymd(ndt.date()),
        ndt.hour(),
        ndt.minute(),
        ndt.second()
    ))
}

fn format_datetime2(dt: tiberius::time::DateTime2, zone: &str) -> Option<String> {
    let date = naive_date(dt.date())?;
    let time = format_time(dt.time())?;
    Some(format!("{}T{}{zone}", format_date_ymd(date), time))
}

/// A decimal or numeric value: the nearest double while it has at most
/// [`MAX_NUMBER_DIGITS`] significant digits, or exact decimal text beyond that.
fn numeric_cell(value: i128, scale: u8) -> Cell {
    let text = decimal_text(value, scale);
    if significant_digits(&text) > MAX_NUMBER_DIGITS {
        return Cell::Text(text);
    }
    text.parse::<f64>().map_or(Cell::Text(text), Cell::Number)
}

/// A decimal's exact text: optional minus sign, integer part ("0" at least),
/// and for scale > 0 a decimal point and exactly `scale` fraction digits.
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

// --- one TLS flight, one TDS message ----------------------------------------

/// A TDS packet header's size.
const TDS_HEADER: usize = 8;
/// The TDS packet type that carries PRELOGIN and the TLS handshake.
const TDS_PRELOGIN: u8 = 0x12;
/// The packet size in force before login negotiates another.
const TDS_PRELOGIN_PACKET: usize = 4096;
/// The end-of-message status bit.
const TDS_EOM: u8 = 0x01;

/// Joins the TDS packets of each prelogin flight into one message. tiberius
/// wraps every flushed TLS write in a PRELOGIN packet of its own, and macOS's
/// TLS stack flushes each handshake record separately; SQL Server 2019 on
/// Linux drops a handshake whose flight arrives as several messages. Everything
/// after the prelogin passes straight through.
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

// --- catalog SQL ------------------------------------------------------------

/// One catalog query: the section it fills, its SQL and its parameters.
#[derive(Debug, PartialEq)]
struct CatalogSection {
    key: &'static str,
    q: String,
    args: Vec<String>,
}

/// Visible user schemas, excluding built-in system and fixed database role
/// schemas (unless one happens to be the caller's own default schema).
const LIST_SCHEMAS: &str = "SELECT s.name AS schema_name, \
CAST(CASE WHEN s.name = SCHEMA_NAME() THEN 1 ELSE 0 END AS BIT) AS is_default, \
CAST(ep.value AS NVARCHAR(MAX)) AS comment \
FROM sys.schemas s \
LEFT JOIN sys.extended_properties ep \
ON ep.class = 3 AND ep.major_id = s.schema_id AND ep.minor_id = 0 AND ep.name = N'MS_Description' \
WHERE s.name NOT IN ('INFORMATION_SCHEMA', 'sys', 'guest', 'db_owner', 'db_accessadmin', 'db_securityadmin', 'db_ddladmin', 'db_backupoperator', 'db_datareader', 'db_datawriter', 'db_denydatareader', 'db_denydatawriter') \
OR s.name = SCHEMA_NAME() \
ORDER BY CASE WHEN s.name = SCHEMA_NAME() THEN 0 ELSE 1 END, s.name";

/// Table and view summary fields, preserving existing aliases (`table_schema`,
/// `table_name`, `table_type`) while adding safe-catalog `estimated_rows` from
/// `sys.partitions` and `comment` from `sys.extended_properties`.
const MS_TABLE_FIELDS: &str = "s.name AS table_schema, \
o.name AS table_name, \
CASE o.type WHEN 'U' THEN 'BASE TABLE' ELSE 'VIEW' END AS table_type, \
ps.estimated_rows, \
CAST(ep.value AS NVARCHAR(MAX)) AS comment";

/// Base FROM/JOIN clause for [`MS_TABLE_FIELDS`]. `sys.partitions` is a
/// metadata-visibility-filtered catalog view (no `VIEW DATABASE STATE`
/// required), aggregated per `object_id` so partitioned tables produce one row.
const MS_TABLE_FROM: &str = "FROM sys.objects o \
JOIN sys.schemas s ON s.schema_id = o.schema_id \
LEFT JOIN (SELECT p.object_id, CAST(SUM(CAST(p.rows AS DECIMAL(38, 0))) AS DECIMAL(38, 0)) AS estimated_rows FROM sys.partitions p WHERE p.index_id IN (0, 1) GROUP BY p.object_id) ps \
ON ps.object_id = o.object_id AND o.type = 'U' \
LEFT JOIN sys.extended_properties ep \
ON ep.class = 1 AND ep.major_id = o.object_id AND ep.minor_id = 0 AND ep.name = N'MS_Description'";

// information_schema cannot pair multi-column FKs reliably on SQL Server (no
// position_in_unique_constraint), so the metadata-visible sys catalog is used.
const MS_FK: &str = "SELECT fk.name AS constraint_name, SCHEMA_NAME(t.schema_id) AS from_schema, t.name AS from_table, pc.name AS column_name, SCHEMA_NAME(rt.schema_id) AS ref_schema, rt.name AS ref_table, rc.name AS ref_column FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id JOIN sys.tables t ON t.object_id = fk.parent_object_id JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id";

/// Appends an optional schema filter with the next positional placeholder.
fn with_schema(q: String, mut args: Vec<String>, clause: &str, val: &str) -> (String, Vec<String>) {
    if val.is_empty() {
        return (q, args);
    }
    args.push(val.to_owned());
    (format!("{q}{clause}@P{}", args.len()), args)
}

fn list_tables_query(schema: &str) -> (String, Vec<String>) {
    let mut q = format!(
        "SELECT {MS_TABLE_FIELDS} {MS_TABLE_FROM} WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0"
    );
    let mut args = Vec::new();
    if !schema.is_empty() {
        q += " AND s.name = @P1";
        args.push(schema.to_owned());
    }
    q += " ORDER BY s.name, o.name";
    (q, args)
}

fn relationships_query() -> String {
    format!(
        "{MS_FK} WHERE t.is_ms_shipped = 0 AND rt.is_ms_shipped = 0 ORDER BY SCHEMA_NAME(t.schema_id), t.name, fk.name, fkc.constraint_column_id"
    )
}

fn resolve_schema_query(table: &str) -> (String, Vec<String>) {
    (
        "SELECT s.name AS table_schema FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND o.name = @P1 ORDER BY s.name".to_owned(),
        vec![table.to_owned()],
    )
}

/// Disambiguates an unqualified `describe_table` lookup: 0 matches returns
/// `Ok(None)`, 1 match returns its schema, and multiple matches error naming
/// every candidate schema.
fn pick_schema(table: &str, found: &[Value]) -> Result<Option<String>> {
    match found {
        [] => Ok(None),
        [only] => Ok(only["table_schema"].as_str().map(str::to_owned)),
        _ => {
            let schemas: Vec<&str> = found
                .iter()
                .filter_map(|row| row["table_schema"].as_str())
                .collect();
            bail!(
                "table \"{table}\" is in several schemas; give one of: {}",
                schemas.join(", ")
            )
        }
    }
}

fn empty_describe_sections() -> SectionResult {
    SectionResult(
        [
            "table",
            "columns",
            "constraints",
            "checks",
            "foreign_keys",
            "referenced_by",
            "indexes",
        ]
        .into_iter()
        .map(|key| (key.to_owned(), affected_result(None)))
        .collect(),
    )
}

fn ms_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        let mut q = format!(
            "SELECT {MS_TABLE_FIELDS} {MS_TABLE_FROM} WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND LOWER(o.name) LIKE '%' + LOWER(@P1) + '%'"
        );
        let mut args = vec![pattern.to_owned()];
        if !schema.is_empty() {
            q += " AND s.name = @P2";
            args.push(schema.to_owned());
        }
        q += " ORDER BY s.name, o.name";
        secs.push(CatalogSection {
            key: "tables",
            q,
            args,
        });
    }
    if kind.is_empty() || kind == "column" {
        let mut q = "SELECT col.table_schema, col.table_name, col.column_name, col.data_type, CAST(ep.value AS NVARCHAR(MAX)) AS comment \
FROM information_schema.columns col \
JOIN sys.schemas s ON s.name = col.table_schema \
JOIN sys.objects o ON o.schema_id = s.schema_id AND o.name = col.table_name AND o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
JOIN sys.columns sc ON sc.object_id = o.object_id AND sc.name = col.column_name \
LEFT JOIN sys.extended_properties ep ON ep.class = 1 AND ep.major_id = sc.object_id AND ep.minor_id = sc.column_id AND ep.name = N'MS_Description' \
WHERE LOWER(col.column_name) LIKE '%' + LOWER(@P1) + '%'".to_owned();
        let mut args = vec![pattern.to_owned()];
        if !schema.is_empty() {
            q += " AND col.table_schema = @P2";
            args.push(schema.to_owned());
        }
        q += " ORDER BY col.table_schema, col.table_name, col.ordinal_position";
        secs.push(CatalogSection {
            key: "columns",
            q,
            args,
        });
    }
    secs
}

fn ms_describe(table: &str, schema: &str) -> Vec<CatalogSection> {
    let table_arg = || vec![table.to_owned()];
    let mut secs = Vec::new();

    let (q, args) = with_schema(
        format!(
            "SELECT {MS_TABLE_FIELDS} {MS_TABLE_FROM} WHERE o.type IN ('U', 'V') AND o.name = @P1"
        ),
        table_arg(),
        " AND s.name = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "table",
        q: q + " ORDER BY s.name, o.name",
        args,
    });

    let (q, args) = with_schema(
        "SELECT col.column_name, col.data_type, col.is_nullable, col.character_maximum_length, col.numeric_precision, col.numeric_scale, col.column_default, sc.is_identity, sc.is_computed, cc.definition AS computed_definition, CAST(ep.value AS NVARCHAR(MAX)) AS comment \
FROM information_schema.columns col \
JOIN sys.schemas s ON s.name = col.table_schema \
JOIN sys.objects o ON o.schema_id = s.schema_id AND o.name = col.table_name AND o.type IN ('U', 'V') \
JOIN sys.columns sc ON sc.object_id = o.object_id AND sc.name = col.column_name \
LEFT JOIN sys.computed_columns cc ON cc.object_id = sc.object_id AND cc.column_id = sc.column_id \
LEFT JOIN sys.extended_properties ep ON ep.class = 1 AND ep.major_id = sc.object_id AND ep.minor_id = sc.column_id AND ep.name = N'MS_Description' \
WHERE col.table_name = @P1".to_owned(),
        table_arg(),
        " AND col.table_schema = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "columns",
        q: q + " ORDER BY col.ordinal_position",
        args,
    });

    let (q, args) = with_schema(
        "SELECT kc.name AS constraint_name, CASE kc.type WHEN 'PK' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END AS constraint_type, c.name AS column_name, CAST(ic.key_ordinal AS INT) AS ordinal_position \
FROM sys.key_constraints kc \
JOIN sys.tables t ON t.object_id = kc.parent_object_id \
JOIN sys.schemas s ON s.schema_id = t.schema_id \
JOIN sys.index_columns ic ON ic.object_id = kc.parent_object_id AND ic.index_id = kc.unique_index_id AND ic.key_ordinal > 0 \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE t.name = @P1".to_owned(),
        table_arg(),
        " AND s.name = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "constraints",
        q: q + " ORDER BY kc.name, ic.key_ordinal",
        args,
    });

    let (q, args) = with_schema(
        "SELECT cc.name AS constraint_name, c.name AS column_name, cc.definition, cc.is_disabled \
FROM sys.check_constraints cc \
JOIN sys.tables t ON t.object_id = cc.parent_object_id \
JOIN sys.schemas s ON s.schema_id = t.schema_id \
LEFT JOIN sys.columns c ON c.object_id = cc.parent_object_id AND c.column_id = cc.parent_column_id \
WHERE t.name = @P1"
            .to_owned(),
        table_arg(),
        " AND s.name = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "checks",
        q: q + " ORDER BY cc.name",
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
        "SELECT i.name AS index_name, i.is_unique, i.is_primary_key, i.type_desc, c.name AS column_name, ic.key_ordinal, ic.is_included_column, ic.is_descending_key, i.filter_definition \
FROM sys.indexes i \
JOIN sys.objects t ON t.object_id = i.object_id AND t.type IN ('U', 'V') \
JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE i.name IS NOT NULL AND t.name = @P1".to_owned(),
        table_arg(),
        " AND SCHEMA_NAME(t.schema_id) = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "indexes",
        q: q + " ORDER BY i.name, ic.key_ordinal, ic.index_column_id",
        args,
    });

    secs
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    use futures_util::stream;
    use serde_json::json;
    use tiberius::Uuid;
    use tiberius::numeric::Numeric;
    use tiberius::time::{Date, DateTime, DateTime2, DateTimeOffset, SmallDateTime, Time};
    use tiberius::xml::XmlData;

    use super::*;
    use crate::config::load_config;
    use crate::json::stringify_pretty;
    use crate::permissions::Op;

    impl StreamRow for Vec<ColumnData<'static>> {
        fn into_cells(self) -> impl Iterator<Item = ColumnData<'static>> {
            self.into_iter()
        }
    }

    fn default_options() -> ExecutionOptions {
        ExecutionOptions {
            compact: false,
            expected_rows_affected: None,
            max_rows_affected: None,
            max_rows: usize::MAX,
            cancel: CancellationToken::new(),
        }
    }

    fn read_plan() -> StatementPlan {
        StatementPlan {
            ops: vec![Op::Read],
            writes: false,
            returns_rows: true,
            has_secondary_write: false,
        }
    }

    fn write_plan(op: Op, returns_rows: bool) -> StatementPlan {
        StatementPlan {
            ops: vec![op],
            writes: true,
            returns_rows,
            has_secondary_write: false,
        }
    }

    impl MssqlAdapter {
        async fn run_read(&self, sql: &str) -> Result<QueryResult> {
            self.execute(sql, &read_plan(), &default_options()).await
        }

        async fn run_write(&self, sql: &str) -> Result<QueryResult> {
            self.execute(sql, &write_plan(Op::Update, false), &default_options())
                .await
        }
    }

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

    /// An adapter built without connecting, for testing pre-pool validation.
    fn offline_adapter(env: &[(&str, &str)]) -> MssqlAdapter {
        let cfg = cfg_with(env);
        let parts = parse_dsn(
            SqlDriver::SqlServer,
            "sqlserver://u:p@127.0.0.1:1?database=d",
        )
        .unwrap();
        let settings = mssql_settings(&parts);
        let config = tiberius_config(&settings, &parts);
        MssqlAdapter {
            cfg,
            settings,
            config,
            pool: Pool::new(MAX_CONNECTIONS, IDLE_TIMEOUT),
        }
    }

    fn settings(dsn: &str) -> MssqlSettings {
        mssql_settings(&parse_dsn(SqlDriver::SqlServer, dsn).unwrap())
    }

    #[test]
    fn settings_fill_in_defaults_with_db_mcp_app_name() {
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
                app_name: "db-mcp".to_owned(),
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
        let s = settings("sqlserver://h?instance=&instancename=Other");
        assert_eq!((s.instance_name, s.port), (None, Some(1433)));
    }

    #[test]
    fn the_app_name_comes_from_app_name_or_appname() {
        assert_eq!(settings("sqlserver://h?app%20name=tool").app_name, "tool");
        assert_eq!(settings("sqlserver://h?appname=other").app_name, "other");
        assert_eq!(settings("sqlserver://h?app+name=a&appname=b").app_name, "a");
        assert_eq!(settings("sqlserver://h?appname=").app_name, "db-mcp");
    }

    fn text_value(cell: Cell) -> String {
        match cell {
            Cell::Text(s) => s,
            other => panic!("not text: {other:?}"),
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
        assert_eq!(number(1250, 2), 12.5);
        assert_eq!(number(-1250, 2), -12.5);
        assert_eq!(number(0, 4), 0.0);
        assert_eq!(number(123456789012345, 0), 123456789012345.0);
        assert_eq!(number(150000000000000000000, 20), 1.5);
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
        assert_eq!(
            decimal_text(i128::MIN, 0),
            "-170141183460469231731687303715884105728"
        );
    }

    #[test]
    fn datetime_renders_naive_wall_time_with_exact_ms_rounding_and_no_z() {
        // 2026-07-29 is day 46230 after 1900-01-01.
        let at = |days, fragments| {
            text_value(cell(ColumnData::DateTime(Some(DateTime::new(
                days, fragments,
            )))))
        };
        assert_eq!(at(46230, 0), "2026-07-29T00:00:00");
        assert_eq!(at(46230, 1), "2026-07-29T00:00:00.003");
        assert_eq!(at(46230, 2), "2026-07-29T00:00:00.007");
        assert_eq!(at(46230, 3), "2026-07-29T00:00:00.01");
        assert_eq!(at(46230, 150), "2026-07-29T00:00:00.5");
        assert_eq!(at(46230, 299), "2026-07-29T00:00:00.997");
        assert_eq!(at(46230, 25_919_999), "2026-07-29T23:59:59.997");
        assert_eq!(at(-53690, 0), "1753-01-01T00:00:00");
        assert_eq!(
            cell(ColumnData::DateTime(Some(DateTime::new(0, 25_920_000)))),
            Cell::Null
        );
    }

    #[test]
    fn smalldatetime_and_date_have_no_shift_or_z() {
        let sdt = SmallDateTime::new(46230, 754);
        assert_eq!(
            text_value(cell(ColumnData::SmallDateTime(Some(sdt)))),
            "2026-07-29T12:34:00"
        );
        assert_eq!(
            cell(ColumnData::SmallDateTime(Some(SmallDateTime::new(0, 1440)))),
            Cell::Null
        );
        let date = |days| text_value(cell(ColumnData::Date(Some(Date::new(days)))));
        assert_eq!(date(0), "0001-01-01");
        assert_eq!(date(739_825), "2026-07-29");
        assert_eq!(date(3_652_058), "9999-12-31");
    }

    #[test]
    fn time_preserves_full_precision_without_date_or_z() {
        let time = |increments, scale| {
            text_value(cell(ColumnData::Time(Some(Time::new(increments, scale)))))
        };
        assert_eq!(time(452_967_891_234, 7), "12:34:56.7891234");
        assert_eq!(time(452_960_000_001, 7), "12:34:56.0000001");
        assert_eq!(time(452_965_000_000, 7), "12:34:56.5");
        assert_eq!(time(452_960_000_000, 7), "12:34:56");
        assert_eq!(time(45_296_789, 3), "12:34:56.789");
        assert_eq!(time(45_296, 0), "12:34:56");
        assert_eq!(time(0, 7), "00:00:00");
        assert_eq!(time(863_999_999_999, 7), "23:59:59.9999999");
        assert_eq!(cell(ColumnData::Time(Some(Time::new(0, 8)))), Cell::Null);
        assert_eq!(
            cell(ColumnData::Time(Some(Time::new(86_400, 0)))),
            Cell::Null
        );
    }

    #[test]
    fn datetime2_is_naive_precise_and_datetimeoffset_is_utc() {
        let dt2 =
            |days, increments, scale| DateTime2::new(Date::new(days), Time::new(increments, scale));
        assert_eq!(
            text_value(cell(ColumnData::DateTime2(Some(dt2(
                739_825,
                452_967_891_234,
                7
            ))))),
            "2026-07-29T12:34:56.7891234"
        );
        assert_eq!(
            text_value(cell(ColumnData::DateTime2(Some(dt2(739_825, 45_296, 0))))),
            "2026-07-29T12:34:56"
        );
        assert_eq!(
            text_value(cell(ColumnData::DateTime2(Some(dt2(
                3_652_058,
                863_999_999_999,
                7
            ))))),
            "9999-12-31T23:59:59.9999999"
        );
        // Stored datetime2 in DateTimeOffset is already UTC; offset only
        // records how it was originally written.
        let dto = DateTimeOffset::new(dt2(739_825, 452_967_891_234, 7), 120);
        assert_eq!(
            text_value(cell(ColumnData::DateTimeOffset(Some(dto)))),
            "2026-07-29T12:34:56.7891234Z"
        );
        let dto_whole = DateTimeOffset::new(dt2(739_825, 45_296, 0), -300);
        assert_eq!(
            text_value(cell(ColumnData::DateTimeOffset(Some(dto_whole)))),
            "2026-07-29T12:34:56Z"
        );
    }

    #[test]
    fn timeout_error_formats_milliseconds_cleanly() {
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

    #[test]
    fn server_error_includes_code_and_safe_line_and_preserves_auth_prefix() {
        assert_eq!(
            format_server_error(208, 1, "", "Invalid object name 'no_such_widget'."),
            "Invalid object name 'no_such_widget'. (SQL Server 208, line 1)"
        );
        // Auth failure prefix must remain at the start so connection::is_auth_failure matches.
        let login = format_server_error(18456, 1, "", "Login failed for user 'sa'.");
        assert!(login.starts_with("Login failed for user 'sa'."), "{login}");
        assert!(login.contains("18456"), "{login}");
        // Stored procedure / trigger internal lines are omitted so we never mislead on SQL position.
        assert_eq!(
            format_server_error(50000, 14, "dbo.tr_audit", "Policy violation"),
            "Policy violation (SQL Server 50000)"
        );
        // Line 0 is omitted.
        assert_eq!(
            format_server_error(547, 0, "", "FK conflict"),
            "FK conflict (SQL Server 547)"
        );
        // No code and no line yields the plain message.
        assert_eq!(format_server_error(0, 0, "", "Plain"), "Plain");
        assert_eq!(
            format_server_error(0, 3, "", "Syntax issue"),
            "Syntax issue (line 3)"
        );
        assert_eq!(
            format_server_error(208, 2, "", ""),
            "SQL Server error (SQL Server 208, line 2)"
        );
    }

    #[test]
    fn private_count_ignores_normal_output_and_preserves_zero_and_large_counts() {
        for n in [0, 1, 1_i64 << 35, -1] {
            let mut count = WriteCount::new();
            let extract_metadata = StreamItem::<Vec<ColumnData<'static>>>::Metadata;
            assert!(count.extract(extract_metadata(names(&["count"]))).is_some());
            let value = || StreamItem::Row(vec![ColumnData::I64(Some(n))]);
            assert!(count.extract(value()).is_some());
            assert_eq!(count.affected, None);
            assert!(
                count
                    .extract(extract_metadata(vec![count.alias.clone()]))
                    .is_none()
            );
            assert!(count.extract(value()).is_none());
            assert_eq!(count.affected, u64::try_from(n).ok());
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    fn text(s: &str) -> ColumnData<'static> {
        ColumnData::String(Some(s.to_owned().into()))
    }

    #[test]
    fn result_sets_disambiguate_duplicate_names_in_projection_order() {
        let mut sets = ResultSets::new(8192);
        let cols = sets.start(names(&["dup", "2", "dup", ""]));
        assert_eq!(cols, names(&["dup", "2", "dup_1", ""]));
        let RowStep::Row(raw) = sets.push_row(vec![
            text("a"),
            ColumnData::I32(Some(1)),
            text("b"),
            ColumnData::I32(None),
        ]) else {
            panic!("expected row");
        };
        let mut collector = RowCollector::with_caps(10, 0, 0);
        collector.set_columns(cols);
        assert!(collector.add(&raw));
        let finished = collector.finish();
        assert_eq!(finished.columns, Some(names(&["dup", "2", "dup_1", ""])));
        assert_eq!(
            finished.rows,
            [json!({"dup": "a", "2": 1, "dup_1": "b", "": null})]
        );
        assert_eq!(sets.finish(false), None);
    }

    #[test]
    fn for_json_chunks_become_one_row_when_the_result_set_ends() {
        let mut sets = ResultSets::new(8192);
        let column = "JSON_F52E2B61-18A1-11d1-B105-00805F49916B";
        assert_eq!(sets.start(names(&[column])), names(&[column]));
        assert_eq!(sets.push_row(vec![text("[{\"a\":")]), RowStep::Buffering);
        assert_eq!(sets.push_row(vec![text("1}]")]), RowStep::Buffering);
        assert_eq!(
            sets.push_row(vec![ColumnData::String(None)]),
            RowStep::Buffering
        );
        let joined = sets.finish(false).unwrap();
        assert_eq!(joined.truncation, None);
        assert_eq!(
            joined.row.get(column),
            Some(&Cell::Text("[{\"a\":1}]".to_owned()))
        );
        assert_eq!(sets.finish(false), None, "only once");

        // An empty FOR XML result is still one row, holding "".
        let column = "XML_F52E2B61-18A1-11d1-B105-00805F49916B";
        sets.start(names(&[column]));
        let joined = sets.finish(false).unwrap();
        assert_eq!(joined.row.get(column), Some(&Cell::Text(String::new())));

        // A second column, or another name, is an ordinary result set.
        sets.start(names(&[column, "x"]));
        assert!(matches!(
            sets.push_row(vec![text("a"), text("b")]),
            RowStep::Row(_)
        ));
        assert_eq!(sets.finish(false), None);
    }

    #[test]
    fn chunk_buffer_caps_allocation_without_splitting_utf8() {
        let mut buf = ChunkBuffer::new(5);
        // Each "é" is 2 UTF-8 bytes.
        assert!(buf.push("é"));
        assert!(buf.push("é"));
        assert_eq!(buf.text, "éé");
        assert!(!buf.overflowed);
        // 3rd "é" crosses the 5-byte cap without splitting a char or allocating past cap.
        assert!(!buf.push("é"));
        assert!(buf.overflowed);
        assert_eq!(buf.text, "éé");
        assert_eq!(buf.text.len(), 4);
        assert_eq!(buf.total_bytes, 6);
        // Subsequent giant chunks never grow `buf.text`.
        assert!(!buf.push(&"x".repeat(100_000)));
        assert_eq!(buf.text, "éé");
        assert_eq!(buf.total_bytes, 100_006);
    }

    #[tokio::test]
    async fn consume_stream_stops_for_json_read_at_chunk_cap_without_double_truncation() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let pulled_in = pulled.clone();
        let items = stream::unfold(0usize, move |i| {
            let pulled = pulled_in.clone();
            async move {
                pulled.fetch_add(1, Ordering::SeqCst);
                match i {
                    0 => Some((Ok(StreamItem::Metadata(names(&[JSON_COLUMN_ID]))), i + 1)),
                    1..=100 => Some((Ok(StreamItem::Row(vec![text("ééé")])), i + 1)),
                    _ => None,
                }
            }
        });
        let mut collector = RowCollector::with_caps(10, 5, 0);
        let mut truncations = Vec::new();
        let ended = consume_stream(
            Box::pin(items),
            Deadline::new(Duration::from_secs(5)),
            &CancellationToken::new(),
            &mut collector,
            chunk_cap_for(5, 0),
            false,
            &mut truncations,
        )
        .await
        .unwrap();
        assert_eq!(ended, Ended::Stopped);
        // Stopped immediately on the very first chunk that crossed 5 bytes (metadata + 1 row).
        assert_eq!(pulled.load(Ordering::SeqCst), 2);
        let mut result = collector.finish();
        apply_chunk_truncations(&mut result, truncations, 5);
        assert_eq!(result.row_count, 1);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("cell limit"));
        assert_eq!(
            result.rows[0][JSON_COLUMN_ID],
            json!("éé... [truncated, at least 6 bytes]")
        );
    }

    #[tokio::test]
    async fn consume_stream_drains_output_writes_fully_and_discards_excess_rows() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let pulled_in = pulled.clone();
        let items = stream::unfold(0usize, move |i| {
            let pulled = pulled_in.clone();
            async move {
                match i {
                    0 => Some((Ok(StreamItem::Metadata(names(&["id"]))), i + 1)),
                    1..=10 => {
                        pulled.fetch_add(1, Ordering::SeqCst);
                        Some((
                            Ok(StreamItem::Row(vec![ColumnData::I32(Some(i as i32))])),
                            i + 1,
                        ))
                    }
                    _ => None,
                }
            }
        });
        let mut collector = RowCollector::with_caps(2, 8192, 0);
        let mut truncations = Vec::new();
        let ended = consume_stream(
            Box::pin(items),
            Deadline::new(Duration::from_secs(5)),
            &CancellationToken::new(),
            &mut collector,
            8192,
            true,
            &mut truncations,
        )
        .await
        .unwrap();
        assert_eq!(ended, Ended::Complete);
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            10,
            "all 10 OUTPUT rows drained"
        );
        let result = collector.finish();
        assert_eq!(result.row_count, 2);
        assert_eq!(result.rows, [json!({"id": 1}), json!({"id": 2})]);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("row limit"));
    }

    #[tokio::test]
    async fn consume_stream_enforces_deadline_and_cancellation_mid_stream() {
        // Metadata + 1 row arrive, then stream stalls forever.
        let stalled = || {
            Box::pin(stream::unfold(0usize, |i| async move {
                match i {
                    0 => Some((Ok(StreamItem::Metadata(names(&["id"]))), 1)),
                    1 => Some((Ok(StreamItem::Row(vec![ColumnData::I32(Some(1))])), 2)),
                    _ => std::future::pending().await,
                }
            }))
        };

        let mut collector = RowCollector::with_caps(10, 8192, 0);
        let mut truncations = Vec::new();
        let started = Instant::now();
        let err = consume_stream(
            stalled(),
            Deadline::new(Duration::from_millis(40)),
            &CancellationToken::new(),
            &mut collector,
            8192,
            false,
            &mut truncations,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Failed::TimedOut), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            trigger.cancel();
        });
        let mut collector = RowCollector::with_caps(10, 8192, 0);
        let mut truncations = Vec::new();
        let err = consume_stream(
            stalled(),
            Deadline::new(Duration::from_secs(5)),
            &cancel,
            &mut collector,
            8192,
            false,
            &mut truncations,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Failed::Cancelled), "{err:?}");
    }

    #[tokio::test]
    async fn consume_explain_stream_bounds_streaming_and_keeps_only_first_result_set() {
        let items = Box::pin(stream::iter(vec![
            Ok(StreamItem::Metadata(names(&["StmtText"]))),
            Ok(StreamItem::Row(vec![text("SELECT 1")])),
            Ok(StreamItem::Metadata(names(&["Other"]))),
            Ok(StreamItem::Row(vec![text("ignored")])),
        ]));
        let mut collector = RowCollector::with_caps(10, 8192, 0);
        let mut truncations = Vec::new();
        let ended = consume_explain_stream(
            items,
            Deadline::new(Duration::from_secs(5)),
            &CancellationToken::new(),
            &mut collector,
            8192,
            &mut truncations,
        )
        .await
        .unwrap();
        assert_eq!(ended, Ended::Stopped);
        let result = collector.finish();
        assert_eq!(result.columns, Some(names(&["StmtText"])));
        assert_eq!(result.rows, [json!({"StmtText": "SELECT 1"})]);

        // Stalled explain stream times out cleanly.
        let stalled = Box::pin(stream::unfold(0usize, |i| async move {
            match i {
                0 => Some((
                    Ok(StreamItem::<Vec<ColumnData<'static>>>::Metadata(names(&[
                        "StmtText",
                    ]))),
                    1,
                )),
                _ => std::future::pending().await,
            }
        }));
        let mut collector = RowCollector::with_caps(10, 8192, 0);
        let mut truncations = Vec::new();
        let err = consume_explain_stream(
            stalled,
            Deadline::new(Duration::from_millis(30)),
            &CancellationToken::new(),
            &mut collector,
            8192,
            &mut truncations,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Failed::TimedOut), "{err:?}");
    }

    #[tokio::test]
    async fn pool_wait_is_bounded_by_deadline_and_cancellation() {
        let pool: Pool<u32> = Pool::new(1, Duration::from_secs(60));
        let _held = pool.get(|| async { Ok(1) }).await.unwrap();

        // Deadline fires while waiting for the sole pool slot.
        let started = Instant::now();
        let waited = race(
            Deadline::new(Duration::from_millis(30)),
            &CancellationToken::new(),
            pool.get(|| async { Ok(2) }),
        )
        .await;
        assert!(matches!(waited, Race::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(2));

        // Cancellation fires while waiting for the sole pool slot.
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let waited = race(
            Deadline::new(Duration::from_secs(5)),
            &cancel,
            pool.get(|| async { Ok(2) }),
        )
        .await;
        assert!(matches!(waited, Race::Cancelled));

        // Dropping the held connection frees the slot immediately.
        drop(_held);
        let next = pool.get(|| async { Ok(3) }).await.unwrap();
        assert_eq!(*next, 3);
    }

    #[tokio::test]
    async fn execute_rejects_unsupported_guarded_shapes_and_cancelled_calls_before_pool() {
        let db = offline_adapter(&[]);

        // Already-cancelled read/write fails before touching pool.
        let opts = default_options();
        opts.cancel.cancel();
        let err = db
            .execute("SELECT 1", &read_plan(), &opts)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");

        // Guarded read rejected.
        let mut opts = default_options();
        opts.expected_rows_affected = Some(1);
        let err = db
            .execute("SELECT 1", &read_plan(), &opts)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("require a write"), "{err}");

        preflight_execute(&write_plan(Op::Update, true), &opts).unwrap();

        // Guarded nested write (writable CTE / DML in FROM) rejected.
        let nested = StatementPlan {
            ops: vec![Op::Create, Op::Update],
            writes: true,
            returns_rows: false,
            has_secondary_write: true,
        };
        let err = db
            .execute(
                "INSERT INTO t2 SELECT id FROM (UPDATE t1 SET a = 1 OUTPUT inserted.id WHERE id = 1) d",
                &nested,
                &opts,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nested write"), "{err}");
    }

    enum ExecScript {
        Ok(Option<u64>),
        CancelAfter(Option<u64>, CancellationToken),
        Hang,
    }

    enum CommitScript {
        Ok,
        IoErr,
        Hang,
        CancelAndHang(CancellationToken),
    }

    struct FakeWriteTx {
        exec_script: Option<ExecScript>,
        commit_script: Option<CommitScript>,
        rollback_ok: bool,
        begun: bool,
        executed: bool,
        committed: bool,
        rolled_back: bool,
        cancelled: bool,
    }

    impl FakeWriteTx {
        fn new(exec_script: ExecScript, commit_script: CommitScript, rollback_ok: bool) -> Self {
            Self {
                exec_script: Some(exec_script),
                commit_script: Some(commit_script),
                rollback_ok,
                begun: false,
                executed: false,
                committed: false,
                rolled_back: false,
                cancelled: false,
            }
        }
    }

    impl WriteTxOps for FakeWriteTx {
        async fn begin(&mut self) -> tiberius::Result<()> {
            self.begun = true;
            Ok(())
        }

        async fn exec(&mut self) -> std::result::Result<(Option<u64>, QueryResult), Failed> {
            self.executed = true;
            match self.exec_script.take().expect("exec once") {
                ExecScript::Ok(n) => Ok((n, affected_result(n))),
                ExecScript::CancelAfter(n, token) => {
                    token.cancel();
                    Ok((n, affected_result(n)))
                }
                ExecScript::Hang => std::future::pending().await,
            }
        }

        async fn commit(&mut self) -> tiberius::Result<()> {
            self.committed = true;
            match self.commit_script.take().expect("commit once") {
                CommitScript::Ok => Ok(()),
                CommitScript::IoErr => Err(tiberius::error::Error::Io {
                    kind: io::ErrorKind::ConnectionReset,
                    message: "reset".to_owned(),
                }),
                CommitScript::Hang => std::future::pending().await,
                CommitScript::CancelAndHang(token) => {
                    token.cancel();
                    std::future::pending().await
                }
            }
        }

        async fn rollback(&mut self) -> bool {
            self.rolled_back = true;
            self.rollback_ok
        }

        async fn cancel_in_flight(&mut self) -> bool {
            self.cancelled = true;
            true
        }
    }

    #[tokio::test]
    async fn consume_stream_for_json_drain_reports_exact_total_and_byte_limit_truncates() {
        // Drained FOR JSON (drain_all=true) counts exact bytes while capping buffer.
        let items = Box::pin(stream::iter(vec![
            Ok(StreamItem::Metadata(names(&[JSON_COLUMN_ID]))),
            Ok(StreamItem::Row(vec![text("abcd")])),
            Ok(StreamItem::Row(vec![text("efgh")])),
            Ok(StreamItem::Row(vec![text("ijkl")])),
        ]));
        let mut collector = RowCollector::with_caps(10, 5, 0);
        let mut truncations = Vec::new();
        let ended = consume_stream(
            items,
            Deadline::new(Duration::from_secs(5)),
            &CancellationToken::new(),
            &mut collector,
            chunk_cap_for(5, 0),
            true,
            &mut truncations,
        )
        .await
        .unwrap();
        assert_eq!(ended, Ended::Complete);
        let mut result = collector.finish();
        apply_chunk_truncations(&mut result, truncations, 5);
        assert_eq!(result.row_count, 1);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("cell limit"));
        assert_eq!(
            result.rows[0][JSON_COLUMN_ID],
            json!("abcde... [truncated, 12 bytes total]")
        );

        // When max_result_bytes < max_cell_bytes, oversized FOR JSON hits byte limit cleanly.
        let items = Box::pin(stream::iter(vec![
            Ok(StreamItem::Metadata(names(&[JSON_COLUMN_ID]))),
            Ok(StreamItem::Row(vec![text(&"x".repeat(200))])),
        ]));
        let mut collector = RowCollector::with_caps(10, 8192, 100);
        let mut truncations = Vec::new();
        let ended = consume_stream(
            items,
            Deadline::new(Duration::from_secs(5)),
            &CancellationToken::new(),
            &mut collector,
            chunk_cap_for(8192, 100),
            false,
            &mut truncations,
        )
        .await
        .unwrap();
        assert_eq!(ended, Ended::Stopped);
        let mut result = collector.finish();
        apply_chunk_truncations(&mut result, truncations, 8192);
        assert_eq!(result.row_count, 0);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("byte limit"));
    }

    #[tokio::test]
    async fn guarded_write_commits_on_match_and_rolls_back_on_mismatch_or_unknown() {
        // Match -> commit and release.
        let mut opts = default_options();
        opts.expected_rows_affected = Some(2);
        let mut tx = FakeWriteTx::new(ExecScript::Ok(Some(2)), CommitScript::Ok, true);
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(out.release_conn);
        assert_eq!(out.result.unwrap().rows_affected, Some(2));
        assert!(tx.begun && tx.executed && tx.committed && !tx.rolled_back);

        // Mismatch -> roll back, never commit, release if rollback succeeded.
        let mut tx = FakeWriteTx::new(ExecScript::Ok(Some(3)), CommitScript::Ok, true);
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("expected 2"), "{err}");
        assert!(!tx.committed && tx.rolled_back);

        // max_rows_affected exceeded -> roll back, never commit.
        let mut max_opts = default_options();
        max_opts.max_rows_affected = Some(1);
        let mut tx = FakeWriteTx::new(ExecScript::Ok(Some(2)), CommitScript::Ok, true);
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &max_opts, &mut tx).await;
        assert!(out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("maximum 1"), "{err}");
        assert!(!tx.committed && tx.rolled_back);

        // Unknown affected count -> roll back, and failed rollback drops dirty conn.
        let mut tx = FakeWriteTx::new(ExecScript::Ok(None), CommitScript::Ok, false);
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(!out.release_conn, "failed rollback must not release conn");
        let err = out.result.unwrap_err();
        assert!(
            err.to_string().contains("cannot verify rows affected"),
            "{err}"
        );
        assert!(!tx.committed && tx.rolled_back);
    }

    #[tokio::test]
    async fn write_tx_never_succeeds_on_cancel_and_reports_unknown_commit_outcome() {
        // Cancel fired during/after exec, before commit -> never commit, never Ok.
        let opts = default_options();
        let mut tx = FakeWriteTx::new(
            ExecScript::CancelAfter(Some(1), opts.cancel.clone()),
            CommitScript::Ok,
            true,
        );
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(!out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("not committed"), "{err}");
        assert!(!tx.committed && tx.cancelled);

        // Cancel during commit -> unknown outcome, never Ok, never release conn.
        let opts = default_options();
        let mut tx = FakeWriteTx::new(
            ExecScript::Ok(Some(1)),
            CommitScript::CancelAndHang(opts.cancel.clone()),
            true,
        );
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(!out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("outcome unknown"), "{err}");

        // Transport error during commit -> unknown outcome, never release conn.
        let opts = default_options();
        let mut tx = FakeWriteTx::new(ExecScript::Ok(Some(1)), CommitScript::IoErr, true);
        let out = run_write_tx(Deadline::new(Duration::from_secs(5)), &opts, &mut tx).await;
        assert!(!out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("outcome unknown"), "{err}");

        // Timeout during commit -> unknown outcome, never release conn.
        let mut tx = FakeWriteTx::new(ExecScript::Ok(Some(1)), CommitScript::Hang, true);
        let out = run_write_tx(Deadline::new(Duration::from_millis(30)), &opts, &mut tx).await;
        assert!(!out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("outcome unknown"), "{err}");

        // Timeout during exec (before commit) -> known timeout, not unknown.
        let mut tx = FakeWriteTx::new(ExecScript::Hang, CommitScript::Ok, true);
        let out = run_write_tx(Deadline::new(Duration::from_millis(30)), &opts, &mut tx).await;
        assert!(!out.release_conn);
        let err = out.result.unwrap_err();
        assert!(err.to_string().contains("Timeout:"), "{err}");
        assert!(!err.to_string().contains("outcome unknown"), "{err}");
        assert!(!tx.committed && tx.cancelled);
    }

    #[tokio::test]
    async fn dropping_in_flight_work_never_releases_dirty_connection() {
        let released = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        struct TrackedConn {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for TrackedConn {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        let pool: Pool<TrackedConn> = Pool::new(1, Duration::from_secs(60));
        {
            let dropped_in = dropped.clone();
            let released_in = released.clone();
            let fut = async {
                let conn = pool
                    .get(|| async {
                        Ok(TrackedConn {
                            dropped: dropped_in,
                        })
                    })
                    .await
                    .unwrap();
                // Simulate hanging mid-query while holding a pooled connection.
                std::future::pending::<()>().await;
                conn.release();
                released_in.store(true, Ordering::SeqCst);
            };
            let mut fut = pin!(fut);
            assert!(futures_util::poll!(&mut fut).is_pending());
        }
        assert!(!released.load(Ordering::SeqCst));
        assert!(dropped.load(Ordering::SeqCst), "dirty connection dropped");
        // Pool slot was freed and no dirty idle connection sits in the pool.
        let fresh_dropped = Arc::new(AtomicBool::new(false));
        let fresh = pool
            .get(|| async {
                Ok(TrackedConn {
                    dropped: fresh_dropped,
                })
            })
            .await
            .unwrap();
        fresh.release();
    }

    #[test]
    fn list_schemas_excludes_system_schemas_and_includes_default_and_comment() {
        assert!(LIST_SCHEMAS.contains("AS schema_name"), "{LIST_SCHEMAS}");
        assert!(LIST_SCHEMAS.contains("AS is_default"), "{LIST_SCHEMAS}");
        assert!(LIST_SCHEMAS.contains("AS comment"), "{LIST_SCHEMAS}");
        assert!(
            LIST_SCHEMAS.contains("sys.extended_properties"),
            "{LIST_SCHEMAS}"
        );
        assert!(
            LIST_SCHEMAS.contains("'INFORMATION_SCHEMA'"),
            "{LIST_SCHEMAS}"
        );
        assert!(LIST_SCHEMAS.contains("'db_owner'"), "{LIST_SCHEMAS}");
    }

    #[test]
    fn relationships_uses_ms_fk_with_required_aliases_and_visible_user_tables() {
        let q = relationships_query();
        assert!(q.starts_with(MS_FK), "{q}");
        for alias in [
            "constraint_name",
            "from_schema",
            "from_table",
            "column_name",
            "ref_schema",
            "ref_table",
            "ref_column",
        ] {
            assert!(q.contains(alias), "missing alias {alias} in {q}");
        }
        assert!(q.contains("t.is_ms_shipped = 0"), "{q}");
        assert!(q.contains("rt.is_ms_shipped = 0"), "{q}");
        assert!(
            q.contains(
                "ORDER BY SCHEMA_NAME(t.schema_id), t.name, fk.name, fkc.constraint_column_id"
            ),
            "{q}"
        );
    }

    #[test]
    fn pick_schema_disambiguates_unqualified_describes() {
        assert_eq!(pick_schema("widgets", &[]).unwrap(), None);
        assert_eq!(
            pick_schema("widgets", &[json!({"table_schema": "dbo"})]).unwrap(),
            Some("dbo".to_owned())
        );
        let err = pick_schema(
            "orders",
            &[
                json!({"table_schema": "archive"}),
                json!({"table_schema": "dbo"}),
            ],
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "table \"orders\" is in several schemas; give one of: archive, dbo"
        );
    }

    #[test]
    fn describe_includes_table_columns_checks_fks_and_indexes_with_compatible_aliases() {
        let secs = ms_describe("gadgets", "dbo");
        let keys: Vec<_> = secs.iter().map(|s| s.key).collect();
        assert_eq!(
            keys,
            [
                "table",
                "columns",
                "constraints",
                "checks",
                "foreign_keys",
                "referenced_by",
                "indexes"
            ]
        );
        assert!(secs.iter().all(|s| s.args == ["gadgets", "dbo"]));

        // Table section: safe sys.partitions estimate + extended property comment.
        assert!(secs[0].q.contains("AS table_schema"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AS table_name"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AS table_type"), "{}", secs[0].q);
        assert!(secs[0].q.contains("estimated_rows"), "{}", secs[0].q);
        assert!(secs[0].q.contains("sys.partitions"), "{}", secs[0].q);
        assert!(
            !secs[0].q.contains("dm_db_partition_stats"),
            "{}",
            secs[0].q
        );
        assert!(secs[0].q.contains("MS_Description"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AND s.name = @P2"), "{}", secs[0].q);

        // Columns section: existing aliases + identity, computed, comment.
        for col in [
            "column_name",
            "data_type",
            "is_nullable",
            "character_maximum_length",
            "numeric_precision",
            "numeric_scale",
            "column_default",
            "is_identity",
            "is_computed",
            "computed_definition",
            "AS comment",
        ] {
            assert!(secs[1].q.contains(col), "missing {col} in {}", secs[1].q);
        }
        assert!(
            secs[1].q.contains("AND col.table_schema = @P2"),
            "{}",
            secs[1].q
        );

        // Constraints section: PK/UNIQUE with existing aliases.
        for col in [
            "AS constraint_name",
            "AS constraint_type",
            "AS column_name",
            "AS ordinal_position",
        ] {
            assert!(secs[2].q.contains(col), "missing {col} in {}", secs[2].q);
        }

        // Checks section: sys.check_constraints.
        assert!(secs[3].q.contains("sys.check_constraints"), "{}", secs[3].q);
        assert!(secs[3].q.contains("cc.definition"), "{}", secs[3].q);
        assert!(secs[3].q.contains("cc.is_disabled"), "{}", secs[3].q);

        // Foreign keys & referenced_by use MS_FK.
        assert_eq!(
            secs[4].q,
            format!(
                "{MS_FK} WHERE t.name = @P1 AND SCHEMA_NAME(t.schema_id) = @P2 ORDER BY fk.name, fkc.constraint_column_id"
            )
        );
        assert_eq!(
            secs[5].q,
            format!(
                "{MS_FK} WHERE rt.name = @P1 AND SCHEMA_NAME(rt.schema_id) = @P2 ORDER BY fk.name, fkc.constraint_column_id"
            )
        );

        // Indexes section: existing aliases + descending + filter.
        for col in [
            "AS index_name",
            "i.is_unique",
            "i.is_primary_key",
            "i.type_desc",
            "AS column_name",
            "ic.key_ordinal",
            "ic.is_included_column",
            "ic.is_descending_key",
            "i.filter_definition",
        ] {
            assert!(secs[6].q.contains(col), "missing {col} in {}", secs[6].q);
        }

        let secs = ms_describe("gadgets", "");
        assert!(secs.iter().all(|s| s.args == ["gadgets"]));
        assert!(!secs[1].q.contains("@P2"), "{}", secs[1].q);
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
        assert!(secs[0].q.contains("AS table_schema"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AS table_name"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AS table_type"), "{}", secs[0].q);
        assert!(secs[0].q.contains("estimated_rows"), "{}", secs[0].q);
        assert!(secs[0].q.contains("AS comment"), "{}", secs[0].q);
        assert!(
            secs[0]
                .q
                .contains("AND s.name = @P2 ORDER BY s.name, o.name"),
            "{}",
            secs[0].q
        );
        assert!(secs[1].q.contains("col.column_name"), "{}", secs[1].q);
        assert!(secs[1].q.contains("AS comment"), "{}", secs[1].q);
        assert!(
            secs[1]
                .q
                .ends_with("AND col.table_schema = @P2 ORDER BY col.table_schema, col.table_name, col.ordinal_position"),
            "{}",
            secs[1].q
        );
        assert!(secs.iter().all(|s| s.args == ["w", "dbo"]));

        let secs = ms_search("w", "", "");
        assert!(!secs[0].q.contains("@P2"), "{}", secs[0].q);
        assert!(secs.iter().all(|s| s.args == ["w"]));
    }

    #[test]
    fn list_tables_uses_safe_catalogs_and_filters_by_schema_only_when_given() {
        let (q, args) = list_tables_query("");
        assert!(q.contains("AS table_schema"), "{q}");
        assert!(q.contains("AS table_name"), "{q}");
        assert!(q.contains("AS table_type"), "{q}");
        assert!(q.contains("estimated_rows"), "{q}");
        assert!(q.contains("sys.partitions"), "{q}");
        assert!(!q.contains("dm_db_partition_stats"), "{q}");
        assert!(q.contains("MS_Description"), "{q}");
        assert!(q.ends_with(" ORDER BY s.name, o.name"), "{q}");
        assert!(args.is_empty());

        let (q, args) = list_tables_query("dbo");
        assert!(
            q.ends_with(" AND s.name = @P1 ORDER BY s.name, o.name"),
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

    const WIDGETS_JSON: &str = "{\n  \"columns\": [\n    \"id\",\n    \"name\"\n  ],\n  \"rows\": [\n    {\n      \"id\": 1,\n      \"name\": \"one\"\n    },\n    {\n      \"id\": 2,\n      \"name\": \"two\"\n    }\n  ],\n  \"row_count\": 2\n}";

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_open_and_probe() {
        let db = live(&[]).await;
        let version = db.probe().await.unwrap();
        assert!(version.starts_with("Microsoft SQL Server"), "{version}");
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
    async fn live_sessions_start_with_expected_options_and_app_name() {
        let db = live(&[]).await;
        let sql = "SELECT CAST(SESSIONPROPERTY('ARITHABORT') AS int) AS arithabort, CASE WHEN @@OPTIONS & 1024 = 1024 THEN 1 ELSE 0 END AS ansi_null_dflt_on, CASE WHEN @@OPTIONS & 512 = 512 THEN 1 ELSE 0 END AS nocount, @@TEXTSIZE AS text_size, @@DATEFIRST AS date_first, APP_NAME() AS app_name";
        let expected = [json!({
            "arithabort": 1,
            "ansi_null_dflt_on": 1,
            "nocount": 0,
            "text_size": 2147483647,
            "date_first": 7,
            "app_name": "db-mcp"
        })];
        assert_eq!(db.run_read(sql).await.unwrap().rows, expected);
        // The explain connection too: the options change plans.
        let plan = db.explain("SELECT id FROM widgets").await.unwrap();
        assert!(plan.row_count > 0);
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_run_read_returns_expected_rows() {
        let db = live(&[]).await;
        let result = db
            .run_read("SELECT id, name FROM widgets WHERE id <= 2 ORDER BY id")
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
    async fn live_run_write_reports_rows_affected_and_guards_transactions() {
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

        // Guard mismatch must roll back the change.
        let mut opts = default_options();
        opts.expected_rows_affected = Some(2);
        let err = db
            .execute(
                "UPDATE widgets SET name = N'rolled_back' WHERE id = 1",
                &write_plan(Op::Update, false),
                &opts,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expected 2"), "{err}");
        let check = db
            .run_read("SELECT name FROM widgets WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(check.rows, [json!({"name": "one"})]);

        // OUTPUT rows are provisional: a mismatch must still roll back.
        let err = db
            .execute(
                "UPDATE widgets SET name = N'nope' OUTPUT inserted.id WHERE id = 1",
                &write_plan(Op::Update, true),
                &opts,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expected 2"), "{err}");
        let check = db
            .run_read("SELECT name FROM widgets WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(check.rows, [json!({"name": "one"})]);
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_output_write_drains_past_max_rows_and_commits() {
        let db = live(&[]).await;
        let mut opts = default_options();
        opts.max_rows = 1;
        opts.expected_rows_affected = Some(2);
        let out = db
            .execute(
                "UPDATE widgets SET name = name OUTPUT inserted.id WHERE id IN (1, 2) -- test",
                &write_plan(Op::Update, true),
                &opts,
            )
            .await
            .unwrap();
        assert_eq!(out.row_count, 1);
        assert_eq!(out.rows_affected, Some(2));
        assert_eq!(out.truncated, Some(true));
        assert_eq!(out.truncated_reason.as_deref(), Some("row limit"));
        assert_in_step(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_a_database_error_includes_code_and_line_and_keeps_the_connection() {
        let db = live(&[]).await;
        let before = session(&db).await;
        let read = db
            .run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            read.to_string(),
            "Invalid object name 'no_such_widget'. (SQL Server 208, line 1)"
        );
        let write = db
            .run_write("DELETE FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            write.to_string(),
            "Invalid object name 'no_such_widget'. (SQL Server 208, line 1)"
        );
        let section = db.describe_table("gadgets", "").await.unwrap();
        let keys: Vec<&str> = section.0.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "table",
                "columns",
                "constraints",
                "checks",
                "foreign_keys",
                "referenced_by",
                "indexes"
            ]
        );
        assert_eq!(session(&db).await, before);
        assert_in_step(&db).await;
    }

    #[tokio::test]
    #[ignore = "needs SQL Server: DB_MCP_TEST_MSSQL_DSN"]
    async fn live_catalog_schemas_tables_relationships_and_types() {
        let db = live(&[]).await;
        let schemas = db.list_schemas().await.unwrap();
        assert!(
            schemas
                .rows
                .iter()
                .any(|r| r["schema_name"] == json!("dbo")),
            "{:?}",
            schemas.rows
        );
        let tables = db.list_tables("dbo").await.unwrap();
        assert!(
            tables
                .rows
                .iter()
                .any(|r| r["table_name"] == json!("widgets") && r.get("estimated_rows").is_some()),
            "{:?}",
            tables.rows
        );
        let rels = db.relationships().await.unwrap();
        assert!(
            rels.rows.iter().any(|r| r["from_table"] == json!("gadgets")
                && r["ref_table"] == json!("widgets")
                && r["column_name"] == json!("widget_id")
                && r["ref_column"] == json!("id")),
            "{:?}",
            rels.rows
        );
        let typed = db
            .run_read(
                "SELECT CAST('2026-07-29' AS date) AS d, \
                        CAST('12:34:56.7891234' AS time(7)) AS t, \
                        CAST('2026-07-29T12:34:56.7891234' AS datetime2(7)) AS dt2, \
                        CAST('2026-07-29T14:34:56.7891234+02:00' AS datetimeoffset(7)) AS dto, \
                        1 AS dup, 2 AS dup",
            )
            .await
            .unwrap();
        assert_eq!(
            typed.columns,
            Some(names(&["d", "t", "dt2", "dto", "dup", "dup_1"]))
        );
        assert_eq!(
            typed.rows,
            [json!({
                "d": "2026-07-29",
                "t": "12:34:56.7891234",
                "dt2": "2026-07-29T12:34:56.7891234",
                "dto": "2026-07-29T12:34:56.7891234Z",
                "dup": 1,
                "dup_1": 2
            })]
        );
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
