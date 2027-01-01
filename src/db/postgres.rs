//! PostgreSQL through tokio-postgres, the port of the TypeScript build's
//! src/db/postgres.ts. A read runs as a portal inside a transaction and
//! fetches one row past the row cap, so the cap bounds what is fetched, not
//! just what is returned: an agent running `SELECT *` on a large table never
//! materialises it. The server's statement_timeout stops a runaway statement
//! in the engine rather than merely abandoning it.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bytes::BytesMut;
use postgres_native_tls::MakeTlsConnector;
use tokio_postgres::config::SslMode;
use tokio_postgres::types::{Format, FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, Row, SimpleQueryMessage};
use url::Url;

use crate::config::ResolvedConfig;
use crate::db::normalize::Cell;
use crate::db::pool::{Pool, Pooled};
use crate::db::rows::{RawRow, RowCollector, affected_result};
use crate::db::{DbAdapter, QueryResult, SectionResult, pg_values};
use crate::drivers::SqlDriver;
use crate::dsn::parse_dsn;
use crate::errors::error_message;
use crate::js::js_trim;

/// pg's pool settings: at most 5 connections, idle ones closed after 5
/// minutes, 10 seconds to connect.
const MAX_CONNECTIONS: usize = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// TLS required, nothing verified (pg's `rejectUnauthorized: false`).
    NoVerify,
}

/// The connection settings pg's Pool took from the DSN and db-mcp's
/// options. Host, port, user, password and database come from
/// [`parse_dsn`] with pg's defaults; TLS from the `ssl` and `sslmode` query
/// options, read as pg-connection-string 2.14 reads them by default. Other
/// query options are ignored, except the ones pg acted on that are not
/// supported here, which fail.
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
    let tls = tls_mode(&query_options(dsn)?)?;

    let mut config = tokio_postgres::Config::new();
    config.host(if parts.host.is_empty() {
        "localhost"
    } else {
        &parts.host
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
        "-c statement_timeout={}",
        cfg.timeout.as_millis().max(1)
    ));
    config.ssl_mode(match tls {
        TlsMode::Off => SslMode::Disable,
        TlsMode::Verify | TlsMode::NoVerify => SslMode::Require,
    });
    Ok((config, tls))
}

/// The DSN's query options as pg-connection-string reads them: names as
/// written (case matters), the last occurrence winning.
fn query_options(dsn: &str) -> Result<HashMap<String, String>> {
    let Ok(url) = Url::parse(js_trim(dsn)) else {
        bail!("could not parse the connection string as a URL");
    };
    Ok(url.query_pairs().into_owned().collect())
}

/// TLS as pg-connection-string 2.14 and pg 8 set it up by default. A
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

    /// Streams a result set through a portal, stopping as soon as a cap is
    /// hit. The connection goes back to the pool only after a clean read.
    async fn query_rows(&self, sql: &str, params: &[&str]) -> Result<QueryResult> {
        let mut client = self.client().await?;
        let result = read_rows(&mut client, sql, params, RowCollector::new(&self.cfg)).await;
        if result.is_ok() {
            client.release();
        }
        result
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
}

#[async_trait::async_trait]
impl DbAdapter for PostgresAdapter {
    fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    async fn run_read(&self, sql: &str) -> Result<QueryResult> {
        self.query_rows(sql, &[]).await
    }

    /// pg's `pool.query(text)`, which uses the simple protocol. Every
    /// statement routed here has a counted command tag.
    async fn run_write(&self, sql: &str) -> Result<QueryResult> {
        let client = self.client().await?;
        let messages = client.simple_query(sql).await.map_err(pg_error)?;
        client.release();
        let rows_affected = messages.iter().rev().find_map(|m| match m {
            SimpleQueryMessage::CommandComplete(n) => Some(*n),
            _ => None,
        });
        Ok(affected_result(rows_affected))
    }

    async fn list_tables(&self, schema: &str) -> Result<QueryResult> {
        let (q, args) = list_tables_query(schema);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.query_rows(&q, &args).await
    }

    async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult> {
        self.sections(pg_describe(table, schema)).await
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
        self.query_rows(&format!("EXPLAIN {sql}"), &[]).await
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

/// pg-cursor's read inside an explicit transaction: prepare, bind a portal,
/// fetch up to the read size, commit. Committing, not rolling back, keeps
/// what pg-cursor's implicit transaction committed, so an
/// `INSERT ... RETURNING` or a data-modifying CTE routed here keeps its
/// effects. Any database error drops the transaction, which rolls it back.
async fn read_rows(
    client: &mut Client,
    sql: &str,
    params: &[&str],
    mut collector: RowCollector,
) -> Result<QueryResult> {
    let tx = client.transaction().await.map_err(pg_error)?;
    let stmt = tx.prepare(sql).await.map_err(pg_error)?;
    collector.set_columns(stmt.columns().iter().map(|c| c.name().to_owned()).collect());
    let portal = tx
        .bind_raw(&stmt, params.iter().map(|p| AnyText(p)))
        .await
        .map_err(pg_error)?;
    // Reading one more than the cap is what makes truncation detectable.
    let read_size = i32::try_from(collector.read_size()).unwrap_or(i32::MAX);
    let rows = tx
        .query_portal(&portal, read_size)
        .await
        .map_err(pg_error)?;
    let mut failed = None;
    for row in &rows {
        match raw_row(row) {
            Ok(raw) => {
                if !collector.add(&raw) {
                    break;
                }
            }
            Err(err) => {
                failed = Some(err);
                break;
            }
        }
    }
    drop(portal);
    // A value that could not be converted fails the read, but pg-cursor's
    // close still committed, and its own errors were swallowed.
    let committed = tx.commit().await.map_err(pg_error);
    if let Some(err) = failed {
        return Err(err);
    }
    committed?;
    Ok(collector.finish())
}

/// A row as pg's row object: each column name once, a repeated name keeping
/// its first position and its last value.
fn raw_row(row: &Row) -> Result<RawRow> {
    let mut cells = Vec::with_capacity(row.len());
    for (i, column) in row.columns().iter().enumerate() {
        let PgCell(cell) = row.try_get(i).map_err(value_error)?;
        cells.push((column.name().to_owned(), cell));
    }
    Ok(RawRow::last_wins(cells))
}

/// The server's message alone for a database error, which is pg's
/// `err.message` (e.g. `relation "no_such_widget" does not exist`);
/// otherwise tokio-postgres's description followed by its causes.
fn pg_error(err: tokio_postgres::Error) -> anyhow::Error {
    if let Some(db) = err.as_db_error() {
        return anyhow!("{}", db.message());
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

/// A value that could not be converted: the conversion's own message (such
/// as "Invalid time value"), as normalize threw it.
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

/// A column value converted as pg converted it ([`pg_values::decode`]).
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

// --- catalog SQL, as postgres.ts wrote it --------------------------------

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
    (format!("{q}{clause}${}", args.len()), args)
}

fn list_tables_query(schema: &str) -> (String, Vec<String>) {
    let mut q = "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW')".to_owned();
    let mut args = Vec::new();
    if schema.is_empty() {
        q += " AND table_schema NOT IN ('pg_catalog', 'information_schema')";
    } else {
        q += " AND table_schema = $1";
        args.push(schema.to_owned());
    }
    q += " ORDER BY table_schema, table_name";
    (q, args)
}

fn pg_search(pattern: &str, kind: &str, schema: &str) -> Vec<CatalogSection> {
    let mut secs = Vec::new();
    if kind.is_empty() || kind == "table" {
        let mut q = "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW') AND LOWER(table_name) LIKE '%' || LOWER($1) || '%'".to_owned();
        let mut args = vec![pattern.to_owned()];
        if schema.is_empty() {
            q += " AND table_schema NOT IN ('pg_catalog', 'information_schema')";
        } else {
            q += " AND table_schema = $2";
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
        let mut q = "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns WHERE LOWER(column_name) LIKE '%' || LOWER($1) || '%'".to_owned();
        let mut args = vec![pattern.to_owned()];
        if schema.is_empty() {
            q += " AND table_schema NOT IN ('pg_catalog', 'information_schema')";
        } else {
            q += " AND table_schema = $2";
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

const PG_FK: &str = "SELECT rc.constraint_name, kcu.table_schema AS from_schema, kcu.table_name AS from_table, kcu.column_name, kcu2.table_schema AS ref_schema, kcu2.table_name AS ref_table, kcu2.column_name AS ref_column FROM information_schema.referential_constraints rc JOIN information_schema.key_column_usage kcu ON kcu.constraint_name = rc.constraint_name AND kcu.constraint_schema = rc.constraint_schema JOIN information_schema.key_column_usage kcu2 ON kcu2.constraint_name = rc.unique_constraint_name AND kcu2.constraint_schema = rc.unique_constraint_schema AND kcu2.ordinal_position = kcu.position_in_unique_constraint";

fn pg_describe(table: &str, schema: &str) -> Vec<CatalogSection> {
    let table_arg = || vec![table.to_owned()];
    let mut secs = Vec::new();

    let (q, args) = with_schema(
        "SELECT column_name, data_type, is_nullable, character_maximum_length, numeric_precision, numeric_scale, column_default FROM information_schema.columns WHERE table_name = $1".to_owned(),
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
        "SELECT tc.constraint_name, tc.constraint_type, kcu.column_name, kcu.ordinal_position FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON kcu.constraint_name = tc.constraint_name AND kcu.constraint_schema = tc.constraint_schema WHERE tc.table_name = $1 AND tc.constraint_type IN ('PRIMARY KEY', 'UNIQUE')".to_owned(),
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
        format!("{PG_FK} WHERE kcu.table_name = $1"),
        table_arg(),
        " AND kcu.table_schema = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "foreign_keys",
        q: q + " ORDER BY rc.constraint_name, kcu.ordinal_position",
        args,
    });

    let (q, args) = with_schema(
        format!("{PG_FK} WHERE kcu2.table_name = $1"),
        table_arg(),
        " AND kcu2.table_schema = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "referenced_by",
        q: q + " ORDER BY rc.constraint_name, kcu.ordinal_position",
        args,
    });

    let (q, args) = with_schema(
        "SELECT indexname AS index_name, indexdef AS definition FROM pg_indexes WHERE tablename = $1".to_owned(),
        table_arg(),
        " AND schemaname = ",
        schema,
    );
    secs.push(CatalogSection {
        key: "indexes",
        q: q + " ORDER BY indexname",
        args,
    });

    secs
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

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
        assert_eq!(c.get_options(), Some("-c statement_timeout=30000"));
        assert_eq!(c.get_ssl_mode(), SslMode::Disable);
        assert_eq!(tls, TlsMode::Off);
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
        // pg sent parseInt(timeoutMs); a timeout under 1 ms becomes 1 ms
        // here, where pg sent 0 and so had none.
        let cases = [("200ms", 200), ("1.5s", 1500), ("2500us", 2), ("500us", 1)];
        for (timeout, ms) in cases {
            let cfg = cfg_with(&[("DB_QUERY_TIMEOUT", timeout)]);
            let (c, _) = pg_config_for(&cfg, "postgres://h", None).unwrap();
            let want = format!("-c statement_timeout={ms}");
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
    fn describe_numbers_the_schema_placeholder_after_the_table() {
        let secs = pg_describe("gadgets", "public");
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
            "SELECT column_name, data_type, is_nullable, character_maximum_length, numeric_precision, numeric_scale, column_default FROM information_schema.columns WHERE table_name = $1 AND table_schema = $2 ORDER BY ordinal_position"
        );
        assert_eq!(
            secs[3].q,
            format!(
                "{PG_FK} WHERE kcu2.table_name = $1 AND kcu2.table_schema = $2 ORDER BY rc.constraint_name, kcu.ordinal_position"
            )
        );
        assert!(secs.iter().all(|s| s.args == ["gadgets", "public"]));

        let secs = pg_describe("gadgets", "");
        assert_eq!(
            secs[4].q,
            "SELECT indexname AS index_name, indexdef AS definition FROM pg_indexes WHERE tablename = $1 ORDER BY indexname"
        );
        assert!(secs.iter().all(|s| s.args == ["gadgets"]));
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

        let secs = pg_search("w", "column", "public");
        assert_eq!(
            secs[0].q,
            "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns WHERE LOWER(column_name) LIKE '%' || LOWER($1) || '%' AND table_schema = $2 ORDER BY table_schema, table_name, ordinal_position"
        );
        assert_eq!(secs[0].args, ["w", "public"]);
    }

    #[test]
    fn list_tables_filters_by_schema_only_when_given() {
        let (q, args) = list_tables_query("");
        assert_eq!(
            q,
            "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_type IN ('BASE TABLE', 'VIEW') AND table_schema NOT IN ('pg_catalog', 'information_schema') ORDER BY table_schema, table_name"
        );
        assert!(args.is_empty());
        let (q, args) = list_tables_query("app");
        assert!(
            q.ends_with(" AND table_schema = $1 ORDER BY table_schema, table_name"),
            "{q}"
        );
        assert_eq!(args, ["app"]);
    }

    // --- live, against the R-PG container ---------------------------------
    //
    // TZ=America/New_York DB_MCP_TEST_PG_DSN=postgres://postgres:smoke@127.0.0.1:55432/postgres \
    //     cargo test --lib db::postgres -- --ignored

    fn live_dsn() -> String {
        std::env::var("DB_MCP_TEST_PG_DSN").unwrap_or_else(|_| {
            panic!(
                "DB_MCP_TEST_PG_DSN is not set: start Postgres 16 (the R-PG recipe) and set it, e.g. postgres://postgres:smoke@127.0.0.1:55432/postgres"
            )
        })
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

    fn live_tz_check() {
        assert_eq!(
            std::env::var("TZ").as_deref(),
            Ok("America/New_York"),
            "run the live Postgres tests with TZ=America/New_York"
        );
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
    async fn live_run_read_matches_the_typescript_build() {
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
        let values = db.run_write("VALUES (1), (2)").await.unwrap();
        assert_eq!(values.rows_affected, Some(2));
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_insert_returning_through_run_read_keeps_its_row() {
        let db = live(&[]).await;
        db.run_write("DELETE FROM gadgets WHERE id = 99")
            .await
            .unwrap();
        let inserted = db
            .run_read("INSERT INTO gadgets (id, label) VALUES (99, 'probe') RETURNING id, label")
            .await
            .unwrap();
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
    async fn live_a_database_error_is_the_server_message() {
        let db = live(&[]).await;
        let read = db
            .run_read("SELECT * FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            read.to_string(),
            r#"relation "no_such_widget" does not exist"#
        );
        let write = db
            .run_write("DELETE FROM no_such_widget")
            .await
            .unwrap_err();
        assert_eq!(
            write.to_string(),
            r#"relation "no_such_widget" does not exist"#
        );
        // The connection that failed was discarded; the pool still serves.
        assert_eq!(db.run_read("SELECT 1 AS one").await.unwrap().row_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_value_that_cannot_be_converted_fails_the_read_but_commits() {
        // As pg-cursor's close committed after normalize threw.
        let db = live(&[]).await;
        db.run_write("DELETE FROM gadgets WHERE id = 98")
            .await
            .unwrap();
        let err = db
            .run_read(
                "INSERT INTO gadgets (id, label) VALUES (98, 'late') RETURNING id, '290000-01-01'::timestamp AS t",
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Invalid time value");
        let read = db
            .run_read("SELECT label FROM gadgets WHERE id = 98")
            .await
            .unwrap();
        assert_eq!(read.rows, [serde_json::json!({"label": "late"})]);
        db.run_write("DELETE FROM gadgets WHERE id = 98")
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_a_closed_adapter_fails_with_pgs_message_and_the_section_key() {
        let db = live(&[]).await;
        db.close().await;
        let err = db.run_read("SELECT 1").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Cannot use a pool after calling end on the pool"
        );
        let err = db.describe_table("gadgets", "").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "columns: Cannot use a pool after calling end on the pool"
        );
        let err = db.search_schema("w", "column", "").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "columns: Cannot use a pool after calling end on the pool"
        );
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
            "canceling statement due to statement timeout"
        );
    }

    #[tokio::test]
    #[ignore = "needs Postgres: DB_MCP_TEST_PG_DSN"]
    async fn live_catalog_tools_match_the_typescript_build() {
        let db = live(&[]).await;
        assert_eq!(
            pretty(&db.describe_table("gadgets", "").await.unwrap()),
            DESCRIBE_GADGETS_JSON
        );
        assert_eq!(pretty(&db.list_tables("").await.unwrap()), LIST_TABLES_JSON);
        assert_eq!(
            pretty(&db.search_schema("WIDG", "", "public").await.unwrap()),
            SEARCH_WIDG_JSON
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
    async fn live_the_type_matrix_matches_the_typescript_build() {
        live_tz_check();
        let db = live(&[]).await;
        let result = db.run_read(TYPE_MATRIX_SQL).await.unwrap();
        let big = format!("{}... [truncated, 10000 bytes total]", "é".repeat(4096));
        assert_eq!(pretty(&result), TYPE_MATRIX_JSON.replace("{BIG}", &big));
    }

    /// The type matrix also used by Task 8's comparison.
    const TYPE_MATRIX_SQL: &str = "SELECT 1::int2 AS i2, 2::int4 AS i4, 3::int8 AS i8, 1.1::float4 AS f4, 2.25::float8 AS f8, 'NaN'::float8 AS fnan, 12.50::numeric AS num, 'NaN'::numeric AS nnan, true AS b, 'x'::text AS t, 'y'::varchar(5) AS v, 'z'::char(3) AS c, 'n'::name AS nm, '00000000-0000-0000-0000-000000000001'::uuid AS u, '{\"b\":1,\"1\":[1.0,2.5,\"s\"],\"a\":{\"x\":null}}'::json AS j, '{\"k\": 10000000000000001}'::jsonb AS jb, decode('68656c6c6f', 'hex') AS by, DATE '2026-07-29' AS d, TIMESTAMP '2026-07-29 12:34:56.789123' AS ts, TIMESTAMPTZ '2026-07-29 12:34:56.789123+02' AS tstz, 'infinity'::timestamp AS tinf, TIME '12:34:56.5' AS tm, '12:34:56+05:30'::timetz AS tmtz, INTERVAL '1 year 2 months 3 days 04:05:06.789' AS iv, '192.168.0.1'::inet AS ip, '10.0.0.0/8'::cidr AS net, '08:00:2b:01:02:03'::macaddr AS mac, 42::oid AS o, 1234.56::money AS m, ARRAY[1, NULL, 3] AS arr, ARRAY[1.5, 2.25]::numeric[] AS narr, point(1, 2) AS pt, NULL AS nul, 'a' AS dup, 'b' AS dup, 3 AS \"2\", repeat('é', 5000) AS big";

    // The TypeScript build's output for the same statements against R-PG,
    // with TZ=America/New_York; {BIG} stands for the capped repeat('é', 5000).
    // Binary differs on purpose: `by` is hex here, where the TypeScript
    // decoded it as UTF-8 ("hello").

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
    "dup",
    "2",
    "big"
  ],
  "rows": [
    {
      "2": 3,
      "i2": 1,
      "i4": 2,
      "i8": "3",
      "f4": 1.1,
      "f8": 2.25,
      "fnan": null,
      "num": "12.50",
      "nnan": "NaN",
      "b": true,
      "t": "x",
      "v": "y",
      "c": "z  ",
      "nm": "n",
      "u": "00000000-0000-0000-0000-000000000001",
      "j": {
        "1": [
          1,
          2.5,
          "s"
        ],
        "b": 1,
        "a": {
          "x": null
        }
      },
      "jb": {
        "k": 10000000000000000
      },
      "by": "0x68656C6C6F",
      "d": "2026-07-29T04:00:00.000Z",
      "ts": "2026-07-29T16:34:56.789Z",
      "tstz": "2026-07-29T10:34:56.789Z",
      "tinf": null,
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
        1.5,
        2.25
      ],
      "pt": {
        "x": 1,
        "y": 2
      },
      "nul": null,
      "dup": "b",
      "big": "{BIG}"
    }
  ],
  "row_count": 1
}"#;

    const DESCRIBE_GADGETS_JSON: &str = r#"{
  "columns": {
    "columns": [
      "column_name",
      "data_type",
      "is_nullable",
      "character_maximum_length",
      "numeric_precision",
      "numeric_scale",
      "column_default"
    ],
    "rows": [
      {
        "column_name": "id",
        "data_type": "integer",
        "is_nullable": "NO",
        "character_maximum_length": null,
        "numeric_precision": 32,
        "numeric_scale": 0,
        "column_default": null
      },
      {
        "column_name": "widget_id",
        "data_type": "integer",
        "is_nullable": "YES",
        "character_maximum_length": null,
        "numeric_precision": 32,
        "numeric_scale": 0,
        "column_default": null
      },
      {
        "column_name": "label",
        "data_type": "text",
        "is_nullable": "YES",
        "character_maximum_length": null,
        "numeric_precision": null,
        "numeric_scale": null,
        "column_default": null
      }
    ],
    "row_count": 3
  },
  "constraints": {
    "columns": [
      "constraint_name",
      "constraint_type",
      "column_name",
      "ordinal_position"
    ],
    "rows": [
      {
        "constraint_name": "gadgets_label_key",
        "constraint_type": "UNIQUE",
        "column_name": "label",
        "ordinal_position": 1
      },
      {
        "constraint_name": "gadgets_pkey",
        "constraint_type": "PRIMARY KEY",
        "column_name": "id",
        "ordinal_position": 1
      }
    ],
    "row_count": 2
  },
  "foreign_keys": {
    "columns": [
      "constraint_name",
      "from_schema",
      "from_table",
      "column_name",
      "ref_schema",
      "ref_table",
      "ref_column"
    ],
    "rows": [
      {
        "constraint_name": "gadgets_widget_id_fkey",
        "from_schema": "public",
        "from_table": "gadgets",
        "column_name": "widget_id",
        "ref_schema": "public",
        "ref_table": "widgets",
        "ref_column": "id"
      }
    ],
    "row_count": 1
  },
  "referenced_by": {
    "columns": [
      "constraint_name",
      "from_schema",
      "from_table",
      "column_name",
      "ref_schema",
      "ref_table",
      "ref_column"
    ],
    "rows": [],
    "row_count": 0
  },
  "indexes": {
    "columns": [
      "index_name",
      "definition"
    ],
    "rows": [
      {
        "index_name": "gadgets_label_key",
        "definition": "CREATE UNIQUE INDEX gadgets_label_key ON public.gadgets USING btree (label)"
      },
      {
        "index_name": "gadgets_pkey",
        "definition": "CREATE UNIQUE INDEX gadgets_pkey ON public.gadgets USING btree (id)"
      },
      {
        "index_name": "gadgets_widget_idx",
        "definition": "CREATE INDEX gadgets_widget_idx ON public.gadgets USING btree (widget_id)"
      }
    ],
    "row_count": 3
  }
}"#;

    const LIST_TABLES_JSON: &str = r#"{
  "columns": [
    "table_schema",
    "table_name",
    "table_type"
  ],
  "rows": [
    {
      "table_schema": "public",
      "table_name": "gadgets",
      "table_type": "BASE TABLE"
    },
    {
      "table_schema": "public",
      "table_name": "widgets",
      "table_type": "BASE TABLE"
    }
  ],
  "row_count": 2
}"#;

    const SEARCH_WIDG_JSON: &str = r#"{
  "tables": {
    "columns": [
      "table_schema",
      "table_name",
      "table_type"
    ],
    "rows": [
      {
        "table_schema": "public",
        "table_name": "widgets",
        "table_type": "BASE TABLE"
      }
    ],
    "row_count": 1
  },
  "columns": {
    "columns": [
      "table_schema",
      "table_name",
      "column_name",
      "data_type"
    ],
    "rows": [
      {
        "table_schema": "public",
        "table_name": "gadgets",
        "column_name": "widget_id",
        "data_type": "integer"
      }
    ],
    "row_count": 1
  }
}"#;
}
