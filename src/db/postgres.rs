//! PostgreSQL through tokio-postgres. Every statement runs as a portal inside
//! an explicit transaction that commits only once its rows are decoded and its
//! row guards hold. Reads fetch up to one extra row. RETURNING writes drain
//! their portals to obtain the full affected count. The server's
//! statement_timeout stops a runaway statement in the engine, and a cancelled
//! or dropped call asks the server to cancel too.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::pin::pin;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bytes::BytesMut;
use futures_util::TryStreamExt;
use postgres_native_tls::MakeTlsConnector;
use serde_json::Value;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{DbError, ErrorPosition, Severity, SqlState};
use tokio_postgres::types::{Format, FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{CancelToken, Client, Row, SimpleQueryMessage, Transaction};
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use url::Url;

use crate::config::ResolvedConfig;
use crate::db::normalize::Cell;
use crate::db::pool::{Pool, Pooled};
use crate::db::rows::{RawRow, RowCollector, affected_result};
use crate::db::{
    DbAdapter, ExecutionOptions, QueryResult, SectionResult, pg_values, unique_column_names,
};
use crate::drivers::SqlDriver;
use crate::dsn::parse_dsn;
use crate::errors::error_message;
use crate::permissions::{Op, StatementPlan};

/// At most 5 connections, idle ones closed after 5
/// minutes, 10 seconds to connect.
const MAX_CONNECTIONS: usize = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a failed or cancelled call waits for the server to confirm the
/// rollback. The transaction cannot commit either way.
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(5);

/// How much longer than the query timeout a commit may take to be answered
/// before its outcome is reported as unknown.
const COMMIT_GRACE: Duration = Duration::from_secs(5);

/// Rows in the first fetch of a result; each later one doubles, up to the
/// maximum. A result that hits the byte cap early so leaves little unread.
const FIRST_FETCH: usize = 64;
const MAX_FETCH: usize = 4096;

/// DSN options pg acted on that this build does not support: client
/// certificates and custom root certificates, and libpq's sslmode semantics.
const UNSUPPORTED_OPTIONS: [&str; 4] = ["sslrootcert", "sslcert", "sslkey", "uselibpqcompat"];

/// How a connection uses TLS, from the DSN's `ssl` and `sslmode` options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// Plain TCP.
    Off,
    /// TLS required, with the certificate chain and the host name verified.
    Verify,
    /// TLS required, certificate verification disabled.
    NoVerify,
}

/// PostgreSQL connection settings. Preserve existing DSN defaults, including
/// the meaning of `ssl` and `sslmode`. Unsupported certificate options fail.
pub fn pg_config(cfg: &ResolvedConfig, dsn: &str) -> Result<(tokio_postgres::Config, TlsMode)> {
    pg_config_for(cfg, dsn, std::env::var("USER").ok())
}

/// [`pg_config`] with `default_user` standing in for `$USER`.
fn pg_config_for(
    cfg: &ResolvedConfig,
    dsn: &str,
    default_user: Option<String>,
) -> Result<(tokio_postgres::Config, TlsMode)> {
    let parts = parse_dsn(SqlDriver::Pgx, dsn)?;
    // TLS option names are case-sensitive. The last occurrence wins.
    let tls = tls_mode(&crate::dsn::parse_query_options(dsn)?.into_iter().collect())?;

    let mut config = tokio_postgres::Config::new();
    config.host(if parts.host.is_empty() {
        "localhost"
    } else {
        // URL authorities bracket IPv6 literals; the resolver takes a host.
        parts
            .host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(&parts.host)
    });
    config.port(if parts.port == 0 { 5432 } else { parts.port });
    let user = if parts.user.is_empty() {
        default_user
    } else {
        Some(parts.user)
    };
    // pg connects to the database named after the user when none is given.
    let dbname = if parts.database.is_empty() {
        user.clone()
    } else {
        Some(parts.database)
    };
    if let Some(user) = user {
        config.user(user);
    }
    if let Some(dbname) = dbname {
        config.dbname(dbname);
    }
    if !parts.password.is_empty() {
        config.password(parts.password);
    }
    config.connect_timeout(CONNECT_TIMEOUT);
    // pg's statement_timeout: server-side cancellation.
    config.options(format!(
        "-c standard_conforming_strings=on -c statement_timeout={}",
        cfg.timeout.as_millis().max(1)
    ));
    config.ssl_mode(match tls {
        TlsMode::Off => SslMode::Disable,
        TlsMode::Verify | TlsMode::NoVerify => SslMode::Require,
    });
    Ok((config, tls))
}

/// Preserve existing DSN semantics. A
/// non-empty `sslmode` decides: `disable` is plain TCP, `no-verify` is TLS
/// without verification, and every other value (`prefer`, `require` and
/// `verify-ca` included) is verified TLS. Otherwise `ssl` does: absent,
/// empty or `0` is plain TCP, `no-verify` is TLS without verification, and
/// any other value is verified TLS (pg took any non-empty string as true).
fn tls_mode(options: &HashMap<String, String>) -> Result<TlsMode> {
    let given = |name: &str| options.get(name).map(String::as_str);
    for name in UNSUPPORTED_OPTIONS {
        // pg read a file named by a non-empty sslrootcert, sslcert or sslkey,
        // and switched to libpq semantics only for uselibpqcompat=true.
        let acted_on = match name {
            "uselibpqcompat" => given(name) == Some("true"),
            _ => given(name).is_some_and(|v| !v.is_empty()),
        };
        if acted_on {
            bail!("postgres DSN option \"{name}\" is not supported");
        }
    }
    match given("sslnegotiation") {
        None | Some("" | "postgres") => {}
        Some("direct") => bail!("postgres DSN option \"sslnegotiation\" is not supported"),
        Some(other) => bail!(
            "Invalid sslnegotiation value: \"{other}\". Valid values are \"postgres\" and \"direct\"."
        ),
    }
    Ok(
        match (given("sslmode").filter(|m| !m.is_empty()), given("ssl")) {
            (Some("disable"), _) => TlsMode::Off,
            (Some("no-verify"), _) => TlsMode::NoVerify,
            (Some(_), _) => TlsMode::Verify,
            (None, None | Some("" | "0")) => TlsMode::Off,
            (None, Some("no-verify")) => TlsMode::NoVerify,
            (None, Some(_)) => TlsMode::Verify,
        },
    )
}

/// The Postgres [`DbAdapter`]: a pool of tokio-postgres clients.
pub struct PostgresAdapter {
    cfg: ResolvedConfig,
    config: tokio_postgres::Config,
    tls: MakeTlsConnector,
    pool: Pool<Client>,
}

impl PostgresAdapter {
    /// Builds the pool and opens one connection (pg's `pool.connect()` and
    /// `release()`), so a bad DSN or an unreachable server fails here.
    pub async fn open(cfg: ResolvedConfig, dsn: &str) -> Result<Self> {
        let (config, tls_mode) = pg_config(&cfg, dsn)?;
        let adapter = PostgresAdapter {
            cfg,
            config,
            tls: tls_connector(tls_mode)?,
            pool: Pool::new(MAX_CONNECTIONS, IDLE_TIMEOUT).reuse_if(|client| !client.is_closed()),
        };
        adapter.client().await?.release();
        Ok(adapter)
    }

    /// A pooled connection, opened if none is idle.
    async fn client(&self) -> Result<Pooled<'_, Client>> {
        self.pool
            .get(|| async {
                let (client, connection) = self
                    .config
                    .connect(self.tls.clone())
                    .await
                    .map_err(pg_error)?;
                // The connection's I/O runs until the client is dropped. One
                // that fails while idle is seen as closed and not reused.
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                Ok(client)
            })
            .await
    }

    /// Runs one statement in its own transaction. Nothing is committed unless
    /// all of it succeeded: a failure, a cancellation or dropping this future
    /// rolls back, and the server is asked to stop a statement still running.
    /// The connection goes back to the pool only after a read is rolled back;
    /// one that ran a write is closed.
    async fn run(&self, run: Run<'_>) -> Result<QueryResult> {
        let mut client = tokio::select! {
            biased;
            () = run.cancel.cancelled() => bail!("cancelled before the statement ran"),
            client = self.client() => client?,
        };
        let mut guard = CancelOnDrop {
            token: Some(client.cancel_token()),
            tls: self.tls.clone(),
        };
        let mut builder = client.build_transaction();
        // Otherwise the role's default applies: an explicit READ WRITE would
        // override a default_transaction_read_only set to protect it.
        if run.read_only {
            builder = builder.read_only(true);
        }
        let tx = tokio::select! {
            biased;
            () = run.cancel.cancelled() => bail!("cancelled before the statement ran"),
            tx = builder.start() => tx.map_err(pg_error)?,
        };

        let cancel = run.cancel.clone();
        let writes = run.writes;
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                guard.fire();
                Err(anyhow!("cancelled; the transaction was not committed"))
            }
            outcome = run_in(&tx, run) => outcome,
        };
        let result = match outcome {
            Ok(result) => result,
            Err(err) => {
                // Waiting means locks are normally gone when the caller sees
                // the error. Unconfirmed, the guard cancels what still runs.
                let rollback = tokio::time::timeout(ROLLBACK_TIMEOUT, tx.rollback()).await;
                if matches!(rollback, Ok(Ok(()))) {
                    guard.disarm();
                }
                return Err(err);
            }
        };

        // Successful reads don't need a commit. Roll back session changes
        // such as SELECT set_config(..., false) before reusing this checkout.
        if !writes {
            tokio::time::timeout(ROLLBACK_TIMEOUT, tx.rollback())
                .await
                .map_err(|_| anyhow!("timed out ending the read transaction"))?
                .map_err(pg_error)?;
            guard.disarm();
            client.release();
            return Ok(result);
        }
        // From here on cancelling could only blur the outcome.
        guard.disarm();
        let limit = self.cfg.timeout.saturating_add(COMMIT_GRACE);
        match tokio::time::timeout(limit, tx.commit()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) if err.as_db_error().is_some_and(rolled_back) => {
                bail!("the commit failed and was rolled back: {}", pg_error(err));
            }
            Ok(Err(err)) => bail!("{OUTCOME_UNKNOWN}: {}", pg_error(err)),
            Err(_) => bail!("{OUTCOME_UNKNOWN}: timed out waiting for the commit"),
        }
        // Not released: the commit also kept any session setting the write
        // changed. standard_conforming_strings=off would make the server read
        // later statements differently from the permission scanner. Resetting
        // here instead could be cancelled, misreporting a committed write.
        Ok(result)
    }

    /// A query of the adapter's own, always in a read-only transaction.
    async fn query_rows(&self, sql: &str, params: &[&str]) -> Result<QueryResult> {
        self.run(Run {
            params,
            ..Run::read(sql, RowCollector::new(&self.cfg))
        })
        .await
    }

    /// Runs catalog queries in order, each result under its key. A failing one
    /// fails the whole call, prefixed with its key, except that an optional
    /// section the role may not read is returned empty and says so.
    async fn sections(&self, sections: Vec<CatalogSection>) -> Result<SectionResult> {
        let mut out = Vec::with_capacity(sections.len());
        for s in sections {
            let args: Vec<&str> = s.args.iter().map(String::as_str).collect();
            let result = match self.query_rows(&s.q, &args).await {
                Ok(result) => result,
                Err(err) if s.optional && is_denied(&err) => QueryResult {
                    truncated: Some(true),
                    truncated_reason: Some(format!("unavailable: {}", error_message(&err))),
                    ..affected_result(None)
                },
                Err(err) => bail!("{}: {}", s.key, error_message(&err)),
            };
            out.push((s.key.to_owned(), result));
        }
        Ok(SectionResult(out))
    }

    /// Resolve exactly one visible relation before running any section.
    async fn resolve(&self, table: &str, schema: &str) -> Result<Option<String>> {
        let (q, args) = resolve_query(table, schema);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let run = Run {
            params: &args,
            // Enough to name the candidates, whatever the row cap is.
            ..Run::read(&q, RowCollector::with_caps(20, 0, 0))
        };
        let found = match self.run(run).await {
            Ok(result) => result.rows,
            Err(err) => bail!("columns: {}", error_message(&err)),
        };
        pick_relation(table, &found)
    }
}

#[async_trait::async_trait]
impl DbAdapter for PostgresAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn execute(
        &self,
        sql: &str,
        plan: &StatementPlan,
        options: &ExecutionOptions,
    ) -> Result<QueryResult> {
        let may_write = self.cfg.perms.iter().any(|op| *op != Op::Read);
        self.run(Run {
            sql,
            params: &[],
            collector: RowCollector::for_query(&self.cfg, options),
            read_only: !plan.writes && !may_write,
            writes: plan.writes,
            options: Some(options),
            cancel: options.cancel.clone(),
            prefix: 0,
        })
        .await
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
        // An OID of zero can match unrelated domain constraints.
        let Some(oid) = self.resolve(table, schema).await? else {
            return Ok(SectionResult(vec![(
                "columns".into(),
                affected_result(None),
            )]));
        };
        self.sections(pg_describe(&oid)).await
    }

    async fn search_schema(
        &self,
        pattern: &str,
        kind: &str,
        schema: &str,
    ) -> Result<SectionResult> {
        self.sections(pg_search(pattern, kind, schema)).await
    }

    async fn explain(&self, sql: &str) -> Result<QueryResult> {
        const EXPLAIN: &str = "EXPLAIN ";
        let q = format!("{EXPLAIN}{sql}");
        self.run(Run {
            prefix: EXPLAIN.len() as u32,
            ..Run::read(&q, RowCollector::new(&self.cfg))
        })
        .await
    }

    async fn probe(&self) -> Result<String> {
        let client = self.client().await?;
        let messages = client
            .simple_query("SELECT version() AS version")
            .await
            .map_err(pg_error)?;
        client.release();
        let version = messages.iter().find_map(|m| match m {
            SimpleQueryMessage::Row(row) => Some(row.try_get("version").ok().flatten()),
            _ => None,
        });
        Ok(version.flatten().unwrap_or("postgres").to_owned())
    }

    async fn close(&self) {
        self.pool.close();
    }
}

/// One statement and how to run it.
struct Run<'a> {
    sql: &'a str,
    params: &'a [&'a str],
    collector: RowCollector,
    /// Whether the transaction is READ ONLY, enforced by the server.
    read_only: bool,
    writes: bool,
    /// The caller's row guards; None for the adapter's own queries.
    options: Option<&'a ExecutionOptions>,
    cancel: CancellationToken,
    /// Characters put before the caller's SQL, left out of error positions.
    prefix: u32,
}

impl<'a> Run<'a> {
    fn read(sql: &'a str, collector: RowCollector) -> Self {
        Run {
            sql,
            params: &[],
            collector,
            read_only: true,
            writes: false,
            options: None,
            cancel: CancellationToken::new(),
            prefix: 0,
        }
    }
}

/// Asks the server to cancel the connection's statement when dropped armed:
/// dropping a query's future only stops waiting for it. The connection must
/// not be reused afterwards, as the request can arrive late.
struct CancelOnDrop {
    token: Option<CancelToken>,
    tls: MakeTlsConnector,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.token = None;
    }

    fn fire(&mut self) {
        // Without a runtime (it is shutting down) statement_timeout is left
        // to stop the statement.
        if let Some(token) = self.token.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let tls = self.tls.clone();
            runtime.spawn(async move {
                let _ = tokio::time::timeout(CONNECT_TIMEOUT, token.cancel_query(tls)).await;
            });
        }
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.fire();
    }
}

/// Everything a statement does before its commit: prepare, bind a portal,
/// fetch, decode, check the row guards. Any error means roll back.
async fn run_in(tx: &Transaction<'_>, run: Run<'_>) -> Result<QueryResult> {
    let db_error = |err| pg_error_after(err, run.prefix);
    let guarded = run.options.is_some_and(ExecutionOptions::guarded);
    // Prepared before the EXPLAIN below, so a mistake in the SQL is reported
    // at its position in it.
    let stmt = tx.prepare(run.sql).await.map_err(db_error)?;
    let counted = run.writes
        && (!(guarded || may_have_cte(run.sql)) || tag_counts_every_write(tx, run.sql).await?);
    if guarded && !counted {
        bail!(
            "cannot verify the rows this statement affects, so it was not run: a row guard needs a single INSERT, UPDATE or DELETE with no other write in a WITH clause or a rewrite rule"
        );
    }

    let mut collector = run.collector;
    let names: Vec<String> = stmt.columns().iter().map(|c| c.name().to_owned()).collect();
    let names = unique_column_names(&names);
    let returns_rows = !names.is_empty();
    collector.set_columns(names.clone());
    let portal = tx
        .bind_raw(&stmt, run.params.iter().map(|p| AnyText(p)))
        .await
        .map_err(db_error)?;

    // A suspended RETURNING portal reports only the last fetch in its command
    // tag. Count all returned rows, including those past the display cap.
    let mut returned = 0_u64;
    let mut left = collector.read_size();
    let mut fetch = FIRST_FETCH;
    let mut collecting = true;
    let tag = loop {
        let size = if collecting {
            fetch.min(left)
        } else {
            MAX_FETCH
        };
        fetch = (fetch * 2).min(MAX_FETCH);
        let size = i32::try_from(size).expect("at most MAX_FETCH");
        let rows = tx.query_portal_raw(&portal, size).await.map_err(db_error)?;
        let mut rows = pin!(rows);
        while let Some(row) = rows.try_next().await.map_err(db_error)? {
            returned += 1;
            if collecting {
                left -= 1;
                collecting = collector.add(&raw_row(&row, &names)?);
            }
            if !collecting && !run.writes {
                break;
            }
        }
        if !collecting && !run.writes {
            break None;
        }
        // None means the portal was suspended with rows left.
        if let Some(count) = rows.rows_affected() {
            break Some(count);
        }
    };

    let affected = if counted && returns_rows {
        Some(returned)
    } else {
        tag.filter(|_| counted)
    };
    if let Some(options) = run.options {
        options.check_affected(affected)?;
    }
    if run.writes && !returns_rows {
        return Ok(affected_result(affected));
    }
    Ok(QueryResult {
        rows_affected: affected,
        ..collector.finish()
    })
}

/// Whether the SQL could hold a WITH clause. A false positive only costs the
/// EXPLAIN that settles it.
fn may_have_cte(sql: &str) -> bool {
    sql.to_ascii_uppercase().contains("WITH")
}

/// Whether the statement's command tag counts all it writes, by its plan,
/// without running it.
async fn tag_counts_every_write(tx: &Transaction<'_>, sql: &str) -> Result<bool> {
    let rows = tx
        .query(&format!("EXPLAIN (FORMAT JSON) {sql}"), &[])
        .await
        .map_err(|err| pg_error_after(err, "EXPLAIN (FORMAT JSON) ".len() as u32))?;
    let [row] = &rows[..] else {
        return Ok(false);
    };
    match row.try_get(0).map_err(value_error)? {
        PgCell(Cell::Json(plans)) => Ok(is_single_write(&plans)),
        _ => Ok(false),
    }
}

/// Whether EXPLAIN's JSON is one plan whose only ModifyTable node is its root.
/// A write in a WITH clause is a second one, counted by no tag, and a rewrite
/// rule adds or replaces whole plans.
fn is_single_write(plans: &Value) -> bool {
    fn writes(plan: &Value) -> usize {
        let children = plan["Plans"].as_array().into_iter().flatten();
        usize::from(plan["Node Type"] == "ModifyTable") + children.map(writes).sum::<usize>()
    }
    match plans.as_array().map(Vec::as_slice) {
        Some([only]) => {
            let plan = &only["Plan"];
            plan["Node Type"] == "ModifyTable" && writes(plan) == 1
        }
        _ => false,
    }
}

/// A row's cells under the result's unique column names.
fn raw_row(row: &Row, names: &[String]) -> Result<RawRow> {
    let mut cells = RawRow::with_capacity(row.len());
    for (i, name) in names.iter().enumerate() {
        let PgCell(cell) = row.try_get(i).map_err(value_error)?;
        cells.insert(name.clone(), cell);
    }
    Ok(cells)
}

const OUTCOME_UNKNOWN: &str = "write outcome unknown; check before retrying";

/// Whether a commit's error proves the transaction rolled back. A FATAL or
/// PANIC can follow a commit already made durable, and a connection exception
/// (class 08) or statement_completion_unknown says nothing of it.
fn rolled_back(err: &DbError) -> bool {
    commit_rolled_back(err.parsed_severity(), err.code().code())
}

fn commit_rolled_back(severity: Option<Severity>, code: &str) -> bool {
    severity == Some(Severity::Error) && !code.starts_with("08") && code != "40003"
}

/// A database error: the server's message, SQLSTATE, position and hint. Its
/// DETAIL and CONTEXT are left out, as they can quote rows and statements the
/// caller never selected.
#[derive(Debug, PartialEq)]
struct PgFailure {
    message: String,
    code: String,
    /// The 1-based character of the caller's SQL it refers to.
    position: Option<u32>,
    hint: Option<String>,
}

impl fmt::Display for PgFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (SQLSTATE {}", self.message, self.code)?;
        if let Some(position) = self.position {
            write!(f, ", at character {position}")?;
        }
        f.write_str(")")?;
        match &self.hint {
            Some(hint) => write!(f, "; hint: {hint}"),
            None => Ok(()),
        }
    }
}

impl StdError for PgFailure {}

/// Whether the role lacked a privilege.
fn is_denied(err: &anyhow::Error) -> bool {
    err.downcast_ref::<PgFailure>()
        .is_some_and(|e| e.code == SqlState::INSUFFICIENT_PRIVILEGE.code())
}

fn pg_error(err: tokio_postgres::Error) -> anyhow::Error {
    pg_error_after(err, 0)
}

/// A [`PgFailure`] for a database error, its position counted after `prefix`
/// characters the adapter put before the SQL; otherwise tokio-postgres's
/// description followed by its causes.
fn pg_error_after(err: tokio_postgres::Error, prefix: u32) -> anyhow::Error {
    if let Some(db) = err.as_db_error() {
        return PgFailure {
            message: db.message().to_owned(),
            code: db.code().code().to_owned(),
            position: match db.position() {
                Some(ErrorPosition::Original(at)) => at.checked_sub(prefix).filter(|at| *at > 0),
                _ => None,
            },
            hint: db.hint().map(str::to_owned),
        }
        .into();
    }
    let mut message = err.to_string();
    let mut cause = err.source();
    while let Some(c) = cause {
        message.push_str(": ");
        message.push_str(&c.to_string());
        cause = c.source();
    }
    anyhow::Error::msg(message)
}

/// A value that could not be decoded: the decoder's own message.
fn value_error(err: tokio_postgres::Error) -> anyhow::Error {
    match err.source() {
        Some(cause) => anyhow!("{cause}"),
        None => anyhow!("{err}"),
    }
}

/// The TLS connector for a mode. Verification uses the system trust store.
fn tls_connector(mode: TlsMode) -> Result<MakeTlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();
    if mode == TlsMode::NoVerify {
        builder
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true);
    }
    Ok(MakeTlsConnector::new(builder.build()?))
}

/// A catalog parameter, sent as untyped text as pg sends its parameters, so
/// the server reads it as whatever type it inferred for the placeholder.
#[derive(Debug)]
struct AnyText<'a>(&'a str);

impl ToSql for AnyText<'_> {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

/// A column value decoded by [`pg_values::decode`].
struct PgCell(Cell);

impl<'a> FromSql<'a> for PgCell {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(PgCell(pg_values::decode(ty, Some(raw))?))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(PgCell(Cell::Null))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

// --- catalog SQL ----------------------------------------------------------
//
// From pg_catalog instead of information_schema, whose
// constraint views hide a table's constraints from a role that can only read
// it, and which has no materialized views. Instead every query keeps to
// relations the role holds some privilege on.

/// One catalog query: the section it fills, its SQL and its parameters.
#[derive(Debug, PartialEq)]
struct CatalogSection {
    key: &'static str,
    q: String,
    args: Vec<String>,
    /// Whether a role that may not read it still gets the other sections.
    optional: bool,
}

/// Tables, partitioned tables, views, materialized views and foreign tables.
const RELATION_KINDS: &str = "('r', 'p', 'v', 'm', 'f')";

/// Whether the role holds any privilege on the relation `c` (a pg_class
/// alias) or its columns: information_schema.tables' own rule.
fn accessible(c: &str) -> String {
    format!(
        "(pg_catalog.pg_has_role({c}.relowner, 'USAGE') OR pg_catalog.has_table_privilege({c}.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') OR pg_catalog.has_any_column_privilege({c}.oid, 'SELECT, INSERT, UPDATE, REFERENCES'))"
    )
}

/// The same for one column `a` (a pg_attribute alias) of `c`.
fn accessible_column(c: &str, a: &str) -> String {
    format!(
        "(pg_catalog.pg_has_role({c}.relowner, 'USAGE') OR pg_catalog.has_column_privilege({c}.oid, {a}.attnum, 'SELECT, INSERT, UPDATE, REFERENCES'))"
    )
}

/// The schema filter: the one in parameter `n`, or without one everything but
/// the system's and other sessions' temporary schemas.
fn schema_filter(schema: &str, n: usize) -> String {
    if schema.is_empty() {
        " AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND NOT pg_catalog.pg_is_other_temp_schema(n.oid)".to_owned()
    } else {
        format!(" AND n.nspname = ${n}")
    }
}

fn with_schema(mut args: Vec<String>, schema: &str) -> Vec<String> {
    if !schema.is_empty() {
        args.push(schema.to_owned());
    }
    args
}

const LIST_SCHEMAS: &str = "SELECT n.nspname AS schema_name, n.nspname = pg_catalog.current_schema() AS is_default, pg_catalog.obj_description(n.oid, 'pg_namespace') AS comment FROM pg_catalog.pg_namespace n WHERE n.nspname <> 'information_schema' AND n.nspname !~ '^pg_' AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') ORDER BY n.nspname";

/// The fields that identify a relation. The row count is the planner's
/// estimate, null for a view or when the table was never analyzed.
const RELATION_FIELDS: &str = "n.nspname AS table_schema, c.relname AS table_name, CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW' WHEN 'f' THEN 'FOREIGN TABLE' ELSE 'BASE TABLE' END AS table_type, CASE WHEN c.relkind <> 'v' AND c.reltuples >= 0 THEN c.reltuples::float8 END AS estimated_rows, pg_catalog.obj_description(c.oid, 'pg_class') AS comment";

const RELATIONS: &str =
    "FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace";

fn list_tables_query(schema: &str) -> (String, Vec<String>) {
    let q = format!(
        "SELECT {RELATION_FIELDS} {RELATIONS} WHERE c.relkind IN {RELATION_KINDS} AND {}{} ORDER BY n.nspname, c.relname",
        accessible("c"),
        schema_filter(schema, 1)
    );
    (q, with_schema(Vec::new(), schema))
}

fn pg_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let args = || with_schema(vec![pattern.to_owned()], schema);
    let filter = schema_filter(schema, 2);
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        secs.push(CatalogSection {
            key: "tables",
            q: format!(
                "SELECT {RELATION_FIELDS} {RELATIONS} WHERE c.relkind IN {RELATION_KINDS} AND {} AND LOWER(c.relname) LIKE '%' || LOWER($1) || '%'{filter} ORDER BY n.nspname, c.relname",
                accessible("c")
            ),
            args: args(),
            optional: false,
        });
    }
    if kind.is_empty() || kind == "column" {
        secs.push(CatalogSection {
            key: "columns",
            q: format!(
                "SELECT n.nspname AS table_schema, c.relname AS table_name, a.attname AS column_name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type {RELATIONS} JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped WHERE c.relkind IN {RELATION_KINDS} AND {} AND LOWER(a.attname) LIKE '%' || LOWER($1) || '%'{filter} ORDER BY n.nspname, c.relname, a.attnum",
                accessible_column("c", "a")
            ),
            args: args(),
            optional: false,
        });
    }
    secs
}

/// Use the same exclusions as list_tables unless the schema is explicit.
fn resolve_query(table: &str, schema: &str) -> (String, Vec<String>) {
    let filter = schema_filter(schema, 2);
    let q = format!(
        "SELECT c.oid::text AS oid, n.nspname AS table_schema {RELATIONS} WHERE c.relname = $1 AND c.relkind IN {RELATION_KINDS} AND {}{filter} ORDER BY n.nspname",
        accessible("c")
    );
    (q, with_schema(vec![table.to_owned()], schema))
}

/// Ask the client to qualify ambiguous names even when one is on the search path.
fn pick_relation(table: &str, found: &[Value]) -> Result<Option<String>> {
    match found {
        [] => Ok(None),
        [first] => Ok(first["oid"].as_str().map(str::to_owned)),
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

/// Foreign keys, one row per column pair, paired by position in the
/// constraint. Both tables must be accessible to the role.
fn foreign_keys(filter: &str, order: &str) -> String {
    format!(
        "SELECT con.conname AS constraint_name, n.nspname AS from_schema, c.relname AS from_table, a.attname AS column_name, rn.nspname AS ref_schema, r.relname AS ref_table, ra.attname AS ref_column FROM pg_catalog.pg_constraint con JOIN pg_catalog.pg_class c ON c.oid = con.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_class r ON r.oid = con.confrelid JOIN pg_catalog.pg_namespace rn ON rn.oid = r.relnamespace CROSS JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(attnum, ref_attnum, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum JOIN pg_catalog.pg_attribute ra ON ra.attrelid = r.oid AND ra.attnum = k.ref_attnum WHERE con.contype = 'f' AND {} AND {} AND {filter} ORDER BY {order}",
        accessible("c"),
        accessible("r")
    )
}

/// Every foreign key once: those Postgres copies to partitions are left out.
fn relationships_query() -> String {
    foreign_keys(
        "COALESCE((to_jsonb(con)->>'conparentid')::oid, 0) = 0",
        "n.nspname, c.relname, con.conname, k.ord",
    )
}

/// The sections describing the relation with this OID.
fn pg_describe(oid: &str) -> Vec<CatalogSection> {
    let section = |key, q: String| CatalogSection {
        key,
        q,
        args: vec![oid.to_owned()],
        optional: key != "columns",
    };
    // Drops the copies of a foreign key made for partitions at its other end.
    let original = |side: &str| {
        format!(
            "con.{side} = $1::oid AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint p WHERE p.oid = (to_jsonb(con)->>'conparentid')::oid AND p.{side} = con.{side})"
        )
    };
    let fk_order = "con.conname, n.nspname, c.relname, k.ord";
    vec![
        section(
            "table",
            format!("SELECT {RELATION_FIELDS} {RELATIONS} WHERE c.oid = $1::oid"),
        ),
        // `b` is a domain's base type, whose length and precision apply.
        section(
            "columns",
            format!(
                // Look up newer catalog fields by name so pre-12 servers
                // return NULL for unsupported generation/identity attributes.
                "SELECT a.attname AS column_name,
                        pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
                        CASE WHEN a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) THEN 'NO' ELSE 'YES' END AS is_nullable,
                        information_schema._pg_char_max_length(b.typid, b.typmod)::int4 AS character_maximum_length,
                        information_schema._pg_numeric_precision(b.typid, b.typmod)::int4 AS numeric_precision,
                        information_schema._pg_numeric_scale(b.typid, b.typmod)::int4 AS numeric_scale,
                        CASE WHEN b.generated = '' THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) END AS column_default,
                        CASE to_jsonb(a)->>'attidentity' WHEN 'a' THEN 'ALWAYS' WHEN 'd' THEN 'BY DEFAULT' END AS identity_generation,
                        CASE WHEN b.generated <> '' THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) END AS generation_expression,
                        (SELECT pg_catalog.array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
                           FROM pg_catalog.pg_enum e WHERE e.enumtypid IN (bt.oid, bt.typelem)) AS enum_values,
                        pg_catalog.col_description(c.oid, a.attnum) AS comment
                 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                 JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
                 CROSS JOIN LATERAL (
                     SELECT CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE a.atttypid END AS typid,
                            CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END AS typmod,
                            COALESCE(to_jsonb(a)->>'attgenerated','') AS generated
                 ) b
                 JOIN pg_catalog.pg_type bt ON bt.oid = b.typid
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
                 WHERE c.oid = $1::oid AND {} ORDER BY a.attnum",
                accessible_column("c", "a")
            ),
        ),
        section(
            "constraints",
            "SELECT con.conname AS constraint_name, CASE con.contype WHEN 'p' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END AS constraint_type, a.attname AS column_name, k.ord::int4 AS ordinal_position FROM pg_catalog.pg_constraint con CROSS JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum WHERE con.conrelid = $1::oid AND con.contype IN ('p', 'u') ORDER BY con.conname, k.ord".to_owned(),
        ),
        section(
            "checks",
            "SELECT con.conname AS constraint_name, pg_catalog.pg_get_constraintdef(con.oid) AS definition FROM pg_catalog.pg_constraint con WHERE con.conrelid = $1::oid AND con.contype = 'c' ORDER BY con.conname".to_owned(),
        ),
        section("foreign_keys", foreign_keys(&original("conrelid"), fk_order)),
        section("referenced_by", foreign_keys(&original("confrelid"), fk_order)),
        section(
            "indexes",
            "SELECT ic.relname AS index_name, pg_catalog.pg_get_indexdef(i.indexrelid) AS definition FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid WHERE i.indrelid = $1::oid ORDER BY ic.relname".to_owned(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;
    use tokio_postgres::config::Host;

    use super::*;
    use crate::config::load_config;
    use crate::json::stringify_pretty;

    /// A postgres config from DB_* variables on top of a minimal DSN setup.
    fn cfg_with(env: &[(&str, &str)]) -> ResolvedConfig {
        let mut vars = vec![("DB_DRIVER", "postgres"), ("DB_DSN", "postgres://h/db")];
        vars.extend_from_slice(env);
        load_config(|k| {
            vars.iter()
                .rev()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap()
    }

    /// pg_config for a DSN, with $USER as "alice".
    fn config(dsn: &str) -> Result<(tokio_postgres::Config, TlsMode)> {
        pg_config_for(&cfg_with(&[]), dsn, Some("alice".to_owned()))
    }

    fn tls(query: &str) -> TlsMode {
        config(&format!("postgres://u@h/d{query}")).unwrap().1
    }

    #[test]
    fn fills_in_pgs_defaults() {
        let (c, tls) = config("postgres://h").unwrap();
        assert_eq!(c.get_hosts(), [Host::Tcp("h".to_owned())]);
        assert_eq!(c.get_ports(), [5432]);
        assert_eq!(c.get_user(), Some("alice"));
        assert_eq!(
            c.get_dbname(),
            Some("alice"),
            "the database is named after the user"
        );
        assert_eq!(c.get_password(), None);
        assert_eq!(c.get_connect_timeout(), Some(&Duration::from_secs(10)));
        assert_eq!(
            c.get_options(),
            Some("-c standard_conforming_strings=on -c statement_timeout=30000")
        );
        assert_eq!(c.get_ssl_mode(), SslMode::Disable);
        assert_eq!(tls, TlsMode::Off);
    }

    #[test]
    fn ipv6_host_is_passed_to_the_resolver_without_brackets() {
        let (c, _) = config("postgres://u:p@[::1]:5432/d").unwrap();
        assert_eq!(c.get_hosts(), [Host::Tcp("::1".to_owned())]);
    }

    #[test]
    fn takes_host_port_credentials_and_database_from_the_dsn() {
        let (c, _) = config("postgres://us%40er:p%3Aw@db.example.com:6543/app").unwrap();
        assert_eq!(c.get_hosts(), [Host::Tcp("db.example.com".to_owned())]);
        assert_eq!(c.get_ports(), [6543]);
        assert_eq!(c.get_user(), Some("us@er"));
        assert_eq!(c.get_password(), Some(&b"p:w"[..]));
        assert_eq!(c.get_dbname(), Some("app"));
    }

    #[test]
    fn an_empty_host_is_localhost() {
        let (c, _) = config("postgres:///d").unwrap();
        assert_eq!(c.get_hosts(), [Host::Tcp("localhost".to_owned())]);
        assert_eq!(c.get_dbname(), Some("d"));
    }

    #[test]
    fn with_no_user_anywhere_neither_user_nor_database_is_set() {
        let (c, _) = pg_config_for(&cfg_with(&[]), "postgres://h", None).unwrap();
        assert_eq!((c.get_user(), c.get_dbname()), (None, None));
        let (c, _) = pg_config_for(&cfg_with(&[]), "postgres://h/d", None).unwrap();
        assert_eq!((c.get_user(), c.get_dbname()), (None, Some("d")));
    }

    #[test]
    fn the_default_user_is_the_user_environment_variable() {
        let (c, _) = pg_config(&cfg_with(&[]), "postgres://h").unwrap();
        assert_eq!(c.get_user(), std::env::var("USER").ok().as_deref());
    }

    #[test]
    fn the_statement_timeout_is_the_query_timeout_in_whole_milliseconds() {
        // PostgreSQL interprets zero as no timeout.
        let cases = [("200ms", 200), ("1.5s", 1500), ("2500us", 2), ("500us", 1)];
        for (timeout, ms) in cases {
            let cfg = cfg_with(&[("DB_QUERY_TIMEOUT", timeout)]);
            let (c, _) = pg_config_for(&cfg, "postgres://h", None).unwrap();
            let want = format!("-c standard_conforming_strings=on -c statement_timeout={ms}");
            assert_eq!(c.get_options(), Some(want.as_str()), "{timeout}");
        }
    }

    #[test]
    fn reads_tls_from_ssl_and_sslmode_as_pg_does() {
        use TlsMode::{NoVerify, Off, Verify};
        let cases = [
            ("", Off),
            ("?ssl=true", Verify),
            ("?ssl=1", Verify),
            ("?ssl=0", Off),
            ("?ssl=", Off),
            ("?ssl=no-verify", NoVerify),
            // pg took any other non-empty string as true, "false" included.
            ("?ssl=false", Verify),
            ("?ssl=yes", Verify),
            ("?sslmode=disable", Off),
            ("?sslmode=prefer", Verify),
            ("?sslmode=require", Verify),
            ("?sslmode=verify-ca", Verify),
            ("?sslmode=verify-full", Verify),
            ("?sslmode=allow", Verify),
            ("?sslmode=no-verify", NoVerify),
            ("?sslmode=", Off),
            ("?ssl=true&sslmode=disable", Off),
            ("?ssl=0&sslmode=require", Verify),
            ("?sslmode=require&sslmode=disable", Off),
            // pg's option names are case-sensitive.
            ("?SSLMODE=require", Off),
            ("?SSL=true", Off),
            // Unsupported options pg would not have acted on are fine.
            (
                "?sslcert=&sslnegotiation=postgres&uselibpqcompat=false",
                Off,
            ),
            ("?sslnegotiation=&application_name=x", Off),
        ];
        for (query, want) in cases {
            assert_eq!(tls(query), want, "{query}");
        }
    }

    #[test]
    fn tls_is_required_whenever_it_is_on() {
        let mode = |query: &str| {
            let (c, _) = config(&format!("postgres://u@h/d{query}")).unwrap();
            c.get_ssl_mode()
        };
        assert_eq!(mode("?ssl=0"), SslMode::Disable);
        assert_eq!(mode("?sslmode=prefer"), SslMode::Require);
        assert_eq!(mode("?ssl=no-verify"), SslMode::Require);
    }

    #[test]
    fn rejects_dsn_options_pg_acted_on_that_are_not_supported() {
        let cases = [
            ("?sslrootcert=/ca.pem", "sslrootcert"),
            ("?sslcert=/client.pem", "sslcert"),
            ("?sslkey=/client.key", "sslkey"),
            ("?uselibpqcompat=true&sslmode=require", "uselibpqcompat"),
            ("?sslnegotiation=direct", "sslnegotiation"),
        ];
        for (query, name) in cases {
            let err = config(&format!("postgres://u@h/d{query}")).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("postgres DSN option \"{name}\" is not supported"),
                "{query}"
            );
        }
    }

    #[test]
    fn rejects_an_sslnegotiation_value_pg_rejected() {
        let err = config("postgres://u@h/d?sslnegotiation=fast").unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"Invalid sslnegotiation value: "fast". Valid values are "postgres" and "direct"."#
        );
    }

    #[test]
    fn a_dsn_that_is_not_a_url_fails() {
        let err = config("not a dsn").unwrap_err();
        assert_eq!(
            err.to_string(),
            "could not parse the connection string as a URL"
        );
    }

    #[test]
    fn any_text_binds_its_text_whatever_the_parameter_type() {
        assert!(<AnyText as ToSql>::accepts(&Type::INT4));
        let param = AnyText("é1");
        let mut out = BytesMut::new();
        assert!(matches!(
            param.to_sql_checked(&Type::NAME, &mut out),
            Ok(IsNull::No)
        ));
        assert_eq!(&out[..], "é1".as_bytes());
        assert!(matches!(param.encode_format(&Type::INT4), Format::Text));
    }

    #[test]
    fn pg_cell_converts_with_pg_values() {
        assert!(<PgCell as FromSql>::accepts(&Type::POINT));
        let PgCell(cell) =
            PgCell::from_sql_nullable(&Type::INT4, Some(&7i32.to_be_bytes())).unwrap();
        assert_eq!(cell, Cell::Number(7.0));
        let PgCell(cell) = PgCell::from_sql_nullable(&Type::INT4, None).unwrap();
        assert_eq!(cell, Cell::Null);
    }

    #[test]
    fn describe_queries_are_scoped_to_one_relation() {
        let secs = pg_describe("16400");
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
        for s in &secs {
            assert_eq!(s.args, ["16400"]);
            assert!(s.q.contains("= $1::oid"), "{}", s.q);
            // information_schema's constraint views hide what a read-only
            // role cannot alter.
            assert!(!s.q.contains("information_schema.t"), "{}", s.q);
            assert_eq!(s.optional, s.key != "columns");
        }
    }

    #[test]
    fn foreign_keys_keep_their_field_names_everywhere() {
        let secs = pg_describe("1");
        for q in [&secs[4].q, &secs[5].q, &relationships_query()] {
            for alias in [
                "constraint_name",
                "from_schema",
                "from_table",
                "column_name",
                "ref_schema",
                "ref_table",
                "ref_column",
            ] {
                assert!(q.contains(&format!(" AS {alias}")), "{alias}: {q}");
            }
            assert!(q.contains(&accessible("c")) && q.contains(&accessible("r")));
        }
    }

    #[test]
    fn search_builds_the_sections_its_kind_asks_for() {
        let keys = |kind| {
            pg_search("w", kind, "")
                .iter()
                .map(|s| s.key)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(""), ["tables", "columns"]);
        assert_eq!(keys("table"), ["tables"]);
        assert_eq!(keys("column"), ["columns"]);

        for s in pg_search("w", "", "public") {
            assert!(s.q.contains(" AND n.nspname = $2 ORDER BY"), "{}", s.q);
            assert_eq!(s.args, ["w", "public"]);
        }
        for s in pg_search("w", "", "") {
            assert!(!s.q.contains("$2"), "{}", s.q);
            assert_eq!(s.args, ["w"]);
        }
    }

    #[test]
    fn list_tables_filters_by_schema_only_when_given() {
        let (q, args) = list_tables_query("");
        assert!(
            q.contains("NOT IN ('pg_catalog', 'information_schema')"),
            "{q}"
        );
        assert!(args.is_empty());
        let (q, args) = list_tables_query("app");
        assert!(
            q.ends_with(" AND n.nspname = $1 ORDER BY n.nspname, c.relname"),
            "{q}"
        );
        assert_eq!(args, ["app"]);
    }

    #[test]
    fn a_table_name_must_be_unambiguous() {
        let row = |oid: &str, schema: &str, on_path: bool| json!({"oid": oid, "table_schema": schema, "on_path": on_path});
        let pick = |rows: &[Value]| pick_relation("t", rows);
        assert_eq!(pick(&[]).unwrap(), None);
        assert_eq!(pick(&[row("1", "a", false)]).unwrap().as_deref(), Some("1"));
        assert!(pick(&[row("2", "public", true), row("1", "a", false)]).is_err());
        assert_eq!(
            pick(&[row("1", "a", false), row("3", "b", false)])
                .unwrap_err()
                .to_string(),
            "table \"t\" is in several schemas; give one of: a, b"
        );
    }

    #[test]
    fn only_a_plan_with_one_write_at_its_root_is_counted_by_its_tag() {
        let scan = json!({"Node Type": "Seq Scan"});
        let write = json!({"Node Type": "ModifyTable", "Plans": [scan]});
        let write_over_write = json!({"Node Type": "ModifyTable", "Plans": [scan, write]});
        let read_over_write =
            json!({"Node Type": "CTE Scan", "Plans": [{"Node Type": "Hash", "Plans": [write]}]});
        assert!(is_single_write(&json!([{"Plan": write}])));
        assert!(!is_single_write(&json!([{"Plan": write_over_write}])));
        assert!(!is_single_write(&json!([{"Plan": read_over_write}])));
        assert!(!is_single_write(&json!([{"Plan": scan}])));
        // A rewrite rule made two statements of it, or none.
        assert!(!is_single_write(&json!([{"Plan": write}, {"Plan": write}])));
        assert!(!is_single_write(&json!([])));
        assert!(!is_single_write(&json!(["Query rewrites to nothing"])));
    }

    #[test]
    fn a_commit_error_proves_a_rollback_only_when_the_server_says_so() {
        let error = Some(Severity::Error);
        assert!(commit_rolled_back(error, "23503"));
        assert!(commit_rolled_back(error, "40001"));
        assert!(!commit_rolled_back(error, "40003"));
        assert!(!commit_rolled_back(error, "08007"));
        assert!(!commit_rolled_back(Some(Severity::Fatal), "57P01"));
        assert!(!commit_rolled_back(None, "23503"));
    }

    #[test]
    fn a_database_error_names_its_code_position_and_hint() {
        let mut err = PgFailure {
            message: "column \"nme\" does not exist".to_owned(),
            code: "42703".to_owned(),
            position: Some(8),
            hint: Some("Perhaps you meant \"name\".".to_owned()),
        };
        assert_eq!(
            err.to_string(),
            "column \"nme\" does not exist (SQLSTATE 42703, at character 8); hint: Perhaps you meant \"name\"."
        );
        err.position = None;
        err.hint = None;
        assert_eq!(
            err.to_string(),
            "column \"nme\" does not exist (SQLSTATE 42703)"
        );
        assert!(!is_denied(&err.into()));
        let denied = PgFailure {
            message: "permission denied".to_owned(),
            code: "42501".to_owned(),
            position: None,
            hint: None,
        };
        assert!(is_denied(&denied.into()));
        assert!(!is_denied(&anyhow!("42501")));
    }

    // --- live, against the R-PG container ---------------------------------
    //
    // DB_MCP_TEST_PG_DSN=postgres://postgres:smoke@127.0.0.1:55432/postgres \
    //     cargo test --lib db::postgres -- --ignored

    fn live_dsn() -> String {
        std::env::var("DB_MCP_TEST_PG_DSN").unwrap_or_else(|_| {
            panic!(
                "DB_MCP_TEST_PG_DSN is not set: start Postgres 16 (the R-PG recipe) and set it, e.g. postgres://postgres:smoke@127.0.0.1:55432/postgres"
            )
        })
    }

    fn options() -> ExecutionOptions {
        ExecutionOptions {
            compact: false,
            expected_rows_affected: None,
            max_rows_affected: None,
            max_rows: usize::MAX,
            cancel: CancellationToken::new(),
        }
    }

    fn plan(ops: &[Op], returns_rows: bool) -> StatementPlan {
        StatementPlan {
            has_secondary_write: false,
            writes: ops.iter().any(|op| *op != Op::Read),
            returns_rows,
            ops: ops.to_vec(),
        }
    }

    impl PostgresAdapter {
        async fn run_read(&self, sql: &str) -> Result<QueryResult> {
            self.execute(sql, &plan(&[Op::Read], true), &options())
                .await
        }

        async fn run_write(&self, sql: &str) -> Result<QueryResult> {
            self.run_guarded(sql, &options()).await
        }

        async fn run_guarded(&self, sql: &str, options: &ExecutionOptions) -> Result<QueryResult> {
            let plan = crate::permissions::authorize(
                sql,
                SqlDriver::Pgx,
                &Op::ALL.into_iter().collect(),
                true,
            )?;
            self.execute(sql, &plan, options).await
        }

        /// Runs several statements outside execute, to set a test up.
        async fn setup(&self, sql: &str) {
            let client = self.client().await.unwrap();
            client.batch_execute(sql).await.unwrap();
            client.release();
        }
    }

    /// An adapter on the live database, with extra DB_* settings.
    async fn live(env: &[(&str, &str)]) -> PostgresAdapter {
        let dsn = live_dsn();
        let mut vars = vec![("DB_DSN", dsn.as_str())];
        vars.extend_from_slice(env);
        PostgresAdapter::open(cfg_with(&vars), &dsn).await.unwrap()
    }

    fn pretty<T: serde::Serialize>(result: &T) -> String {
        stringify_pretty(&serde_json::to_value(result).unwrap())
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_open_and_probe() {
        let db = live(&[]).await;
        let version = db.probe().await.unwrap();
        assert!(version.contains("PostgreSQL 16"), "{version}");
        db.close().await;
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_open_fails_when_nothing_listens() {
        let cfg = cfg_with(&[]);
        let Err(err) = PostgresAdapter::open(cfg, "postgres://u:p@127.0.0.1:1/d").await else {
            panic!("opened a connection to port 1");
        };
        let message = error_message(&err);
        assert!(
            message.starts_with("error connecting to server: "),
            "{message}"
        );
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_tls_follows_the_dsn() {
        // The container serves plain TCP only.
        let dsn = live_dsn();
        let with_option = |option: &str| {
            let separator = if dsn.contains('?') { '&' } else { '?' };
            format!("{dsn}{separator}{option}")
        };
        let Err(err) = PostgresAdapter::open(cfg_with(&[]), &with_option("sslmode=require")).await
        else {
            panic!("connected with TLS required to a server without TLS");
        };
        let message = error_message(&err);
        assert!(message.contains("TLS"), "{message}");
        let db = PostgresAdapter::open(cfg_with(&[]), &with_option("sslmode=disable"))
            .await
            .unwrap();
        assert!(db.probe().await.unwrap().contains("PostgreSQL"));
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_run_read_returns_rows_in_projection_order() {
        let db = live(&[]).await;
        let result = db
            .run_read("SELECT id, name FROM widgets ORDER BY id")
            .await
            .unwrap();
        assert_eq!(pretty(&result), WIDGETS_JSON);
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_the_row_cap_truncates_and_stops_fetching() {
        let db = live(&[("DB_MAX_ROWS", "1")]).await;
        let result = db
            .run_read("SELECT id, name FROM widgets ORDER BY id")
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.truncated, Some(true));
        assert_eq!(result.truncated_reason.as_deref(), Some("row limit"));

        let db = live(&[("DB_MAX_ROWS", "5")]).await;
        let started = Instant::now();
        let result = db
            .run_read("SELECT g FROM generate_series(1, 10000000) g")
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(result.row_count, 5);
        assert_eq!(result.truncated, Some(true));
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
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
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_insert_returning_gives_its_rows_and_its_count() {
        let db = live(&[]).await;
        db.run_write("DELETE FROM gadgets WHERE id = 99")
            .await
            .unwrap();
        let inserted = db
            .run_write("INSERT INTO gadgets (id, label) VALUES (99, 'probe') RETURNING id, label")
            .await
            .unwrap();
        assert_eq!(inserted.rows_affected, Some(1));
        assert_eq!(
            inserted.rows,
            [serde_json::json!({"id": 99, "label": "probe"})]
        );
        let read = db
            .run_read("SELECT label FROM gadgets WHERE id = 99")
            .await
            .unwrap();
        assert_eq!(read.rows, [serde_json::json!({"label": "probe"})]);
        let deleted = db
            .run_write("DELETE FROM gadgets WHERE id = 99")
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected, Some(1));
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_database_error_names_its_code_and_position() {
        let db = live(&[]).await;
        let read = db
            .run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            read.to_string(),
            r#"relation "no_such_widget" does not exist (SQLSTATE 42P01, at character 15)"#
        );
        let write = db
            .run_write("DELETE FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            write.to_string(),
            r#"relation "no_such_widget" does not exist (SQLSTATE 42P01, at character 13)"#
        );
        let explain = db
            .explain("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(explain.to_string(), read.to_string());
        // The connection that failed was discarded; the pool still serves.
        assert_eq!(db.run_read("SELECT 1 AS one").await.unwrap().row_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_value_that_cannot_be_decoded_rolls_the_write_back() {
        let db = live(&[]).await;
        db.run_write("DELETE FROM gadgets WHERE id = 98")
            .await
            .unwrap();
        let deep = "repeat('[', 600) || repeat(']', 600)";
        let err = db
            .run_write(&format!(
                "INSERT INTO gadgets (id, label) VALUES (98, 'late') RETURNING id, ({deep})::json AS j"
            ))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a json value nested deeper than 512 levels"
        );
        let read = db
            .run_read("SELECT label FROM gadgets WHERE id = 98")
            .await
            .unwrap();
        assert_eq!(read.row_count, 0);
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_row_guards_roll_back_before_the_commit() {
        let db = live(&[("DB_MAX_ROWS", "3")]).await;
        db.setup(
            "DROP TABLE IF EXISTS pg_guard; CREATE TABLE pg_guard AS SELECT g AS n FROM generate_series(1, 200) g",
        )
        .await;
        let left = || async {
            db.run_read("SELECT count(*)::int4 AS n FROM pg_guard")
                .await
                .unwrap()
                .rows[0]["n"]
                .clone()
        };
        let at_most = |n| ExecutionOptions {
            max_rows_affected: Some(n),
            ..options()
        };
        let err = db
            .run_guarded("DELETE FROM pg_guard WHERE n > 0", &at_most(10))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("got 200"), "{err}");
        assert_eq!(left().await, 200);

        // No tag counts both writes, so it is refused without being run.
        let both = "WITH x AS (DELETE FROM pg_guard WHERE n = 1) DELETE FROM pg_guard WHERE n = 2";
        let err = db.run_guarded(both, &at_most(500)).await.unwrap_err();
        assert!(err.to_string().contains("cannot verify"), "{err}");
        assert_eq!(left().await, 200);

        // A CTE that only reads is fine, and the count covers the rows past
        // the row cap too.
        let counted = "WITH x AS (SELECT 150 AS n) DELETE FROM pg_guard g USING x WHERE g.n <= x.n RETURNING g.n";
        let err = db.run_guarded(counted, &at_most(149)).await.unwrap_err();
        assert!(err.to_string().contains("got 150"), "{err}");
        assert_eq!(left().await, 200);
        let result = db.run_guarded(counted, &at_most(150)).await.unwrap();
        assert_eq!(result.rows_affected, Some(150));
        assert_eq!((result.row_count, result.truncated), (3, Some(true)));
        assert_eq!(left().await, 50);

        // Unguarded it runs, but claims no count.
        let result = db
            .run_write("WITH x AS (DELETE FROM pg_guard WHERE n = 200 RETURNING n) SELECT n FROM x")
            .await
            .unwrap();
        assert_eq!((result.row_count, result.rows_affected), (1, None));
        assert_eq!(left().await, 49);
        db.setup("DROP TABLE pg_guard").await;
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_commit_the_server_refuses_is_not_a_success() {
        let db = live(&[]).await;
        db.setup(
            "DROP TABLE IF EXISTS pg_deferred; CREATE TABLE pg_deferred (n int, CONSTRAINT one UNIQUE (n) DEFERRABLE INITIALLY DEFERRED)",
        )
        .await;
        let err = db
            .run_write("INSERT INTO pg_deferred VALUES (1), (1)")
            .await
            .unwrap_err();
        let message = error_message(&err);
        assert!(message.contains("rolled back: duplicate key"), "{message}");
        // The DETAIL would quote the duplicate key.
        assert!(!message.contains("(n)=(1)"), "{message}");
        let read = db.run_read("SELECT n FROM pg_deferred").await.unwrap();
        assert_eq!(read.row_count, 0);
        db.setup("DROP TABLE pg_deferred").await;
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_session_settings_from_a_read_do_not_affect_later_statements() {
        let db = live(&[]).await;
        db.run_read("SELECT set_config('standard_conforming_strings', 'off', false)")
            .await
            .unwrap();
        let result = db
            .run_read("SELECT current_setting('standard_conforming_strings') AS strings")
            .await
            .unwrap();
        assert_eq!(result.rows[0]["strings"], "on");
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_session_settings_from_a_write_do_not_affect_later_statements() {
        let db = live(&[]).await;
        db.setup("DROP TABLE IF EXISTS pg_session; CREATE TABLE pg_session (v text)")
            .await;
        let settings = || async {
            db.run_read("SELECT current_setting('standard_conforming_strings') AS strings, current_setting('statement_timeout') AS timeout")
                .await
                .unwrap()
                .rows
        };
        let before = settings().await;
        assert_eq!(before, [json!({"strings": "on", "timeout": "30s"})]);
        let written = db
            .run_write("INSERT INTO pg_session VALUES (set_config('standard_conforming_strings', 'off', false)), (set_config('statement_timeout', '0', false))")
            .await
            .unwrap();
        assert_eq!(written.rows_affected, Some(2));
        assert_eq!(settings().await, before);
        db.setup("DROP TABLE pg_session").await;
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_reads_on_a_read_only_config_cannot_write() {
        let sql = "SELECT nextval('pg_ro_seq') AS n";
        let db = live(&[]).await;
        db.setup("DROP SEQUENCE IF EXISTS pg_ro_seq; CREATE SEQUENCE pg_ro_seq")
            .await;
        let err = db.run_read(sql).await.unwrap_err();
        assert!(err.to_string().contains("read-only transaction"), "{err}");
        let writer = live(&[("DB_PERMISSIONS", "read,create")]).await;
        assert_eq!(
            writer.run_read(sql).await.unwrap().rows,
            [json!({"n": "1"})]
        );
        db.setup("DROP SEQUENCE pg_ro_seq").await;
    }

    /// The server processes still running the marked statement.
    async fn running(db: &PostgresAdapter, marker: &str) -> usize {
        db.run_read(&format!(
            "SELECT pid FROM pg_stat_activity WHERE state = 'active' AND pid <> pg_backend_pid() AND query LIKE '%{marker}%'"
        ))
        .await
        .unwrap()
        .row_count
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_cancelling_or_dropping_a_call_stops_it_in_the_server() {
        let db = live(&[]).await;
        let started = Instant::now();
        let cancelled = options();
        let read = plan(&[Op::Read], true);
        let (result, ()) = tokio::join!(
            db.execute("SELECT pg_sleep(20) /* cancel_me */", &read, &cancelled),
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(running(&db, "cancel_me").await, 1);
                cancelled.cancel.cancel();
            }
        );
        let err = result.unwrap_err();
        assert!(err.to_string().starts_with("cancelled"), "{err}");
        assert_eq!(running(&db, "cancel_me").await, 0);

        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            db.run_read("SELECT pg_sleep(20) /* drop_me */"),
        );
        assert!(dropped.await.is_err());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(running(&db, "drop_me").await, 0);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_read_only_role_sees_constraints_but_not_other_tables() {
        let admin = live(&[]).await;
        let clean =
            "DROP SCHEMA IF EXISTS mcp_v2_a, mcp_v2_b CASCADE; DROP ROLE IF EXISTS mcp_v2_reader;";
        admin.setup(clean).await;
        admin
            .setup(
                "CREATE SCHEMA mcp_v2_a; CREATE SCHEMA mcp_v2_b;
                 CREATE TYPE mcp_v2_a.mood AS ENUM ('sad', 'happy');
                 CREATE TABLE mcp_v2_a.parent (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, mood mcp_v2_a.mood NOT NULL, price numeric(10,2) CONSTRAINT positive CHECK (price > 0));
                 CREATE TABLE mcp_v2_a.child (id int PRIMARY KEY, parent_id int CONSTRAINT to_parent REFERENCES mcp_v2_a.parent);
                 CREATE TABLE mcp_v2_a.hidden (id int PRIMARY KEY, parent_id int CONSTRAINT from_hidden REFERENCES mcp_v2_a.parent);
                 CREATE TABLE mcp_v2_b.child (id int);
                 CREATE MATERIALIZED VIEW mcp_v2_a.summary AS SELECT 1 AS total;
                 COMMENT ON TABLE mcp_v2_a.parent IS 'the parents';
                 COMMENT ON COLUMN mcp_v2_a.parent.mood IS 'how it feels';
                 CREATE ROLE mcp_v2_reader LOGIN PASSWORD 'reader';
                 GRANT USAGE ON SCHEMA mcp_v2_a, mcp_v2_b TO mcp_v2_reader;
                 GRANT SELECT ON mcp_v2_a.parent, mcp_v2_a.child, mcp_v2_a.summary, mcp_v2_b.child TO mcp_v2_reader;",
            )
            .await;
        let mut url = Url::parse(&live_dsn()).unwrap();
        url.set_username("mcp_v2_reader").unwrap();
        url.set_password(Some("reader")).unwrap();
        let reader = PostgresAdapter::open(cfg_with(&[]), url.as_str())
            .await
            .unwrap();

        let schemas = reader.list_schemas().await.unwrap();
        for schema in ["mcp_v2_a", "mcp_v2_b"] {
            assert!(schemas.rows.iter().any(|r| r["schema_name"] == schema));
        }
        let tables = reader.list_tables("mcp_v2_a").await.unwrap();
        let found: Vec<_> = tables
            .rows
            .iter()
            .map(|r| (&r["table_name"], &r["table_type"]))
            .collect();
        assert_eq!(
            found,
            [
                (&json!("child"), &json!("BASE TABLE")),
                (&json!("parent"), &json!("BASE TABLE")),
                (&json!("summary"), &json!("MATERIALIZED VIEW")),
            ]
        );

        let parent = reader.describe_table("parent", "").await.unwrap();
        let rows = |sections: &SectionResult, key: &str| {
            let (_, result) = sections.0.iter().find(|(k, _)| k == key).unwrap();
            result.rows.clone()
        };
        assert_eq!(rows(&parent, "table")[0]["comment"], "the parents");
        let columns = rows(&parent, "columns");
        assert_eq!(columns[0]["identity_generation"], "ALWAYS");
        assert_eq!(columns[1]["data_type"], "mcp_v2_a.mood");
        assert_eq!(columns[1]["enum_values"], json!(["sad", "happy"]));
        assert_eq!(columns[1]["comment"], "how it feels");
        assert_eq!(columns[2]["data_type"], "numeric(10,2)");
        assert_eq!(columns[2]["numeric_scale"], 2);
        assert_eq!(
            rows(&parent, "constraints")[0]["constraint_type"],
            "PRIMARY KEY"
        );
        assert_eq!(rows(&parent, "checks")[0]["constraint_name"], "positive");
        let referenced_by = rows(&parent, "referenced_by");
        assert_eq!(referenced_by.len(), 1, "{referenced_by:?}");
        assert_eq!(referenced_by[0]["constraint_name"], "to_parent");
        let summary = reader.describe_table("summary", "mcp_v2_a").await.unwrap();
        assert_eq!(rows(&summary, "columns")[0]["column_name"], "total");
        let hidden = reader.describe_table("hidden", "mcp_v2_a").await.unwrap();
        assert!(rows(&hidden, "columns").is_empty());

        let err = reader.describe_table("child", "").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "table \"child\" is in several schemas; give one of: mcp_v2_a, mcp_v2_b"
        );
        let edges = reader.relationships().await.unwrap().rows;
        assert!(edges.contains(&json!({
            "constraint_name": "to_parent",
            "from_schema": "mcp_v2_a",
            "from_table": "child",
            "column_name": "parent_id",
            "ref_schema": "mcp_v2_a",
            "ref_table": "parent",
            "ref_column": "id"
        })));
        assert!(!edges.iter().any(|e| e["constraint_name"] == "from_hidden"));
        reader.close().await;
        admin
            .setup("DROP SCHEMA mcp_v2_a, mcp_v2_b CASCADE; DROP ROLE mcp_v2_reader")
            .await;
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_closed_adapter_identifies_the_failed_section() {
        let db = live(&[]).await;
        db.close().await;
        let err = db.run_read("SELECT 1").await.unwrap_err();
        assert_eq!(err.to_string(), "connection pool is closed");
        let err = db.describe_table("gadgets", "").await.unwrap_err();
        assert_eq!(err.to_string(), "columns: connection pool is closed");
        let err = db.search_schema("w", "column", "").await.unwrap_err();
        assert_eq!(err.to_string(), "columns: connection pool is closed");
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_the_pool_reuses_a_connection_after_a_clean_read() {
        let db = live(&[]).await;
        let pid = || async {
            db.run_read("SELECT pg_backend_pid() AS pid")
                .await
                .unwrap()
                .rows[0]["pid"]
                .clone()
        };
        let first = pid().await;
        assert_eq!(pid().await, first);
        db.run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_ne!(
            pid().await,
            first,
            "a failed read's connection is not reused"
        );
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_statement_timeout_cancels_in_the_server() {
        let db = live(&[("DB_QUERY_TIMEOUT", "200ms")]).await;
        let err = db.run_read("SELECT pg_sleep(2)").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "canceling statement due to statement timeout (SQLSTATE 57014)"
        );
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_catalog_tools_describe_the_sample_tables() {
        let db = live(&[]).await;
        let SectionResult(sections) = db.describe_table("gadgets", "").await.unwrap();
        let section = |key: &str| {
            let (_, result) = sections.iter().find(|(k, _)| k == key).unwrap();
            result.rows.clone()
        };
        let columns: Vec<_> = section("columns")
            .iter()
            .map(|c| {
                json!([
                    c["column_name"],
                    c["data_type"],
                    c["is_nullable"],
                    c["numeric_precision"]
                ])
            })
            .collect();
        assert_eq!(
            columns,
            [
                json!(["id", "integer", "NO", 32]),
                json!(["widget_id", "integer", "YES", 32]),
                json!(["label", "text", "YES", null]),
            ]
        );
        assert_eq!(
            section("constraints"),
            [
                json!({"constraint_name": "gadgets_label_key", "constraint_type": "UNIQUE", "column_name": "label", "ordinal_position": 1}),
                json!({"constraint_name": "gadgets_pkey", "constraint_type": "PRIMARY KEY", "column_name": "id", "ordinal_position": 1}),
            ]
        );
        assert_eq!(
            section("foreign_keys"),
            [json!({
                "constraint_name": "gadgets_widget_id_fkey",
                "from_schema": "public",
                "from_table": "gadgets",
                "column_name": "widget_id",
                "ref_schema": "public",
                "ref_table": "widgets",
                "ref_column": "id"
            })]
        );
        assert!(section("referenced_by").is_empty() && section("checks").is_empty());
        assert!(section("indexes").contains(&json!({
            "index_name": "gadgets_pkey",
            "definition": "CREATE UNIQUE INDEX gadgets_pkey ON public.gadgets USING btree (id)"
        })));
        let tables = db.list_tables("public").await.unwrap().rows;
        for name in ["gadgets", "widgets"] {
            assert!(
                tables
                    .iter()
                    .any(|t| t["table_name"] == name && t["table_type"] == "BASE TABLE")
            );
        }
        let SectionResult(found) = db.search_schema("WIDG", "", "public").await.unwrap();
        assert!(found[0].1.rows.iter().any(|t| t["table_name"] == "widgets"));
        assert!(
            found[1]
                .1
                .rows
                .iter()
                .any(|c| c["column_name"] == "widget_id")
        );
        // The adapter answers a table it cannot find with empty sections;
        // tools.rs turns that into the "not found" error.
        let none = db.describe_table("gadgets", "nope").await.unwrap();
        assert!(none.0.iter().all(|(_, r)| r.row_count == 0));
        let plan = db
            .explain("SELECT id FROM widgets WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(plan.columns, Some(vec!["QUERY PLAN".to_owned()]));
        assert!(plan.row_count >= 1);
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_the_type_matrix_keeps_every_value() {
        let db = live(&[]).await;
        let result = db.run_read(TYPE_MATRIX_SQL).await.unwrap();
        let big = format!("{}... [truncated, 10000 bytes total]", "é".repeat(4096));
        assert_eq!(pretty(&result), TYPE_MATRIX_JSON.replace("{BIG}", &big));
    }

    const TYPE_MATRIX_SQL: &str = "SELECT 1::int2 AS i2, 2::int4 AS i4, 3::int8 AS i8, 1.1::float4 AS f4, 2.25::float8 AS f8, 'NaN'::float8 AS fnan, 12.50::numeric AS num, 'NaN'::numeric AS nnan, true AS b, 'x'::text AS t, 'y'::varchar(5) AS v, 'z'::char(3) AS c, 'n'::name AS nm, '00000000-0000-0000-0000-000000000001'::uuid AS u, '{\"b\":1,\"1\":[1.0,2.5,\"s\"],\"a\":{\"x\":null}}'::json AS j, '{\"k\": 10000000000000001}'::jsonb AS jb, decode('68656c6c6f', 'hex') AS by, DATE '2026-07-29' AS d, TIMESTAMP '2026-07-29 12:34:56.789123' AS ts, TIMESTAMPTZ '2026-07-29 12:34:56.789123+02' AS tstz, 'infinity'::timestamp AS tinf, TIME '12:34:56.5' AS tm, '12:34:56+05:30'::timetz AS tmtz, INTERVAL '1 year 2 months 3 days 04:05:06.789' AS iv, '192.168.0.1'::inet AS ip, '10.0.0.0/8'::cidr AS net, '08:00:2b:01:02:03'::macaddr AS mac, 42::oid AS o, 1234.56::money AS m, ARRAY[1, NULL, 3] AS arr, ARRAY[1.5, 2.25]::numeric[] AS narr, point(1, 2) AS pt, NULL AS nul, 'a' AS dup, 'b' AS dup, 3 AS \"2\", repeat('é', 5000) AS big";

    // {BIG} stands for the capped repeat('é', 5000).

    const WIDGETS_JSON: &str = r#"{
  "columns": [
    "id",
    "name"
  ],
  "rows": [
    {
      "id": 1,
      "name": "one"
    },
    {
      "id": 2,
      "name": "two"
    }
  ],
  "row_count": 2
}"#;

    const TYPE_MATRIX_JSON: &str = r#"{
  "columns": [
    "i2",
    "i4",
    "i8",
    "f4",
    "f8",
    "fnan",
    "num",
    "nnan",
    "b",
    "t",
    "v",
    "c",
    "nm",
    "u",
    "j",
    "jb",
    "by",
    "d",
    "ts",
    "tstz",
    "tinf",
    "tm",
    "tmtz",
    "iv",
    "ip",
    "net",
    "mac",
    "o",
    "m",
    "arr",
    "narr",
    "pt",
    "nul",
    "dup",
    "dup_1",
    "2",
    "big"
  ],
  "rows": [
    {
      "i2": 1,
      "i4": 2,
      "i8": "3",
      "f4": 1.1,
      "f8": 2.25,
      "fnan": "NaN",
      "num": "12.50",
      "nnan": "NaN",
      "b": true,
      "t": "x",
      "v": "y",
      "c": "z  ",
      "nm": "n",
      "u": "00000000-0000-0000-0000-000000000001",
      "j": {
        "b": 1,
        "1": [
          1.0,
          2.5,
          "s"
        ],
        "a": {
          "x": null
        }
      },
      "jb": {
        "k": "10000000000000001"
      },
      "by": "0x68656C6C6F",
      "d": "2026-07-29",
      "ts": "2026-07-29T12:34:56.789123",
      "tstz": "2026-07-29T10:34:56.789123Z",
      "tinf": "infinity",
      "tm": "12:34:56.5",
      "tmtz": "12:34:56+05:30",
      "iv": {
        "years": 1,
        "months": 2,
        "days": 3,
        "hours": 4,
        "minutes": 5,
        "seconds": 6,
        "milliseconds": 789
      },
      "ip": "192.168.0.1",
      "net": "10.0.0.0/8",
      "mac": "08:00:2b:01:02:03",
      "o": 42,
      "m": "$1,234.56",
      "arr": [
        1,
        null,
        3
      ],
      "narr": [
        "1.5",
        "2.25"
      ],
      "pt": {
        "x": 1,
        "y": 2
      },
      "nul": null,
      "dup": "a",
      "dup_1": "b",
      "2": 3,
      "big": "{BIG}"
    }
  ],
  "row_count": 1,
  "truncated": true,
  "truncated_reason": "cell limit"
}"#;
}
