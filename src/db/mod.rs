//! The database core: the result every tool returns, the seam between the
//! tools and the three drivers, and what the drivers share.

pub mod mssql;
pub mod normalize;
pub mod oracle;
pub mod oracle_values;
pub mod pg_values;
pub mod pool;
pub mod postgres;
pub mod rows;

use std::sync::Arc;

use anyhow::{Result, bail};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedConfig;
use crate::drivers::SqlDriver;
use crate::permissions::StatementPlan;
pub use rows::unique_column_names;

/// Result before optional compact formatting. Only confirmed counts are returned.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueryResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    /// Row objects, keys in projection order.
    pub rows: Vec<Value>,
    pub row_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_affected: Option<u64>,
}

/// A describe/search result: named sections in insertion order, each its own
/// result set, serialised as one JSON object.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SectionResult(pub Vec<(String, QueryResult)>);

impl Serialize for SectionResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, result) in &self.0 {
            map.serialize_entry(name, result)?;
        }
        map.end()
    }
}

/// Limits for a single statement. Row guards are checked by the driver inside
/// the transaction, before committing, independently of the result row limit.
#[derive(Clone, Debug)]
pub struct ExecutionOptions {
    pub compact: bool,
    pub expected_rows_affected: Option<u64>,
    pub max_rows_affected: Option<u64>,
    pub max_rows: usize,
    pub cancel: CancellationToken,
}

impl ExecutionOptions {
    pub fn guarded(&self) -> bool {
        self.expected_rows_affected.is_some() || self.max_rows_affected.is_some()
    }

    pub fn check_affected(&self, count: Option<u64>) -> Result<()> {
        if self.cancel.is_cancelled() {
            bail!("cancelled before commit");
        }
        if !self.guarded() {
            return Ok(());
        }
        let Some(actual) = count else {
            bail!("cannot verify rows affected; refusing to commit");
        };
        if let Some(expected) = self.expected_rows_affected
            && actual != expected
        {
            bail!("expected {expected} rows affected, got {actual}; refusing to commit");
        }
        if let Some(max) = self.max_rows_affected
            && actual > max
        {
            bail!("maximum {max} rows affected, got {actual}; refusing to commit");
        }
        Ok(())
    }
}

/// The seam between the tools and the three drivers. Each adapter owns its
/// pool, placeholder syntax, timeout mechanism, row-cap strategy and catalog
/// SQL.
#[async_trait::async_trait]
pub trait DbAdapter: Send + Sync {
    fn cfg(&self) -> &ResolvedConfig;

    /// Execute exactly the authorized statement. A mutation may also return rows.
    async fn execute(
        &self,
        sql: &str,
        plan: &StatementPlan,
        options: &ExecutionOptions,
    ) -> Result<QueryResult>;

    async fn list_schemas(&self) -> Result<QueryResult>;
    async fn relationships(&self) -> Result<QueryResult>;

    /// Base tables and views, optionally filtered by schema/owner.
    async fn list_tables(&self, schema: &str) -> Result<QueryResult>;

    /// Columns, PK/unique constraints, foreign keys (both directions), indexes.
    /// A table it cannot see gives empty sections; the describe_table tool
    /// turns that into an error.
    async fn describe_table(&self, table: &str, schema: &str) -> Result<SectionResult>;

    /// Tables and/or columns matching a case-insensitive name substring.
    async fn search_schema(&self, pattern: &str, kind: &str, schema: &str)
    -> Result<SectionResult>;

    /// The engine's plan for a read statement, without executing it.
    async fn explain(&self, sql: &str) -> Result<QueryResult>;

    /// Verifies the connection works and reports the server version.
    async fn probe(&self) -> Result<String>;

    async fn close(&self);
}

/// Opens the configured driver and verifies it can connect.
pub async fn open_adapter(cfg: &ResolvedConfig, dsn: &str) -> Result<Arc<dyn DbAdapter>> {
    match cfg.sql_driver {
        SqlDriver::Pgx => Ok(Arc::new(
            postgres::PostgresAdapter::open(cfg.clone(), dsn).await?,
        )),
        SqlDriver::SqlServer => Ok(Arc::new(mssql::MssqlAdapter::open(cfg.clone(), dsn).await?)),
        SqlDriver::Oracle => Ok(Arc::new(
            oracle::OracleAdapter::open(cfg.clone(), dsn).await?,
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::config::load_config;
    use crate::db::rows::affected_result;
    use crate::json::stringify_pretty;

    #[test]
    fn guards_require_reliable_counts_and_respect_cancellation() {
        let mut opts = ExecutionOptions {
            compact: false,
            expected_rows_affected: None,
            max_rows_affected: None,
            max_rows: 5,
            cancel: CancellationToken::new(),
        };
        opts.check_affected(None).unwrap();
        opts.max_rows_affected = Some(5);
        assert!(opts.check_affected(None).is_err());
        opts.check_affected(Some(5)).unwrap();
        assert!(opts.check_affected(Some(6)).is_err());
        opts.expected_rows_affected = Some(0);
        assert!(opts.check_affected(Some(1)).is_err());
        opts.check_affected(Some(0)).unwrap();
        opts.cancel.cancel();
        assert!(opts.check_affected(Some(0)).is_err());
    }

    /// The output of a future that finishes without waiting on anything.
    fn ready<F: Future>(fut: F) -> F::Output {
        match pin!(fut).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the future waited"),
        }
    }

    #[test]
    fn a_section_result_is_one_object_in_insertion_order() {
        let sections = SectionResult(vec![
            ("zeta".to_owned(), affected_result(None)),
            ("alpha".to_owned(), affected_result(Some(2))),
        ]);
        assert_eq!(
            stringify_pretty(&serde_json::to_value(&sections).unwrap()),
            "{\n  \"zeta\": {\n    \"rows\": [],\n    \"row_count\": 0\n  },\n  \"alpha\": {\n    \"rows\": [],\n    \"row_count\": 0,\n    \"rows_affected\": 2\n  }\n}"
        );
        assert_eq!(
            stringify_pretty(&serde_json::to_value(SectionResult::default()).unwrap()),
            "{}"
        );
    }

    fn cfg_for(driver: &str, dsn: &str) -> ResolvedConfig {
        let env = [("DB_DRIVER", driver), ("DB_DSN", dsn)];
        load_config(|k| {
            env.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap()
    }

    #[test]
    fn open_adapter_hands_postgres_the_dsn() {
        // The DSN is read before any connection is made.
        let dsn = "postgres://h/db?sslkey=/client.key";
        let Err(err) = ready(open_adapter(&cfg_for("postgresql", dsn), dsn)) else {
            panic!("postgres opened");
        };
        assert_eq!(
            err.to_string(),
            "postgres DSN option \"sslkey\" is not supported"
        );
    }

    #[test]
    fn open_adapter_hands_sql_server_the_dsn() {
        // The DSN is read before any connection is made.
        let Err(err) = ready(open_adapter(&cfg_for("mssql", "x://h/db"), "not a url")) else {
            panic!("sql server opened");
        };
        assert_eq!(
            err.to_string(),
            "could not parse the connection string as a URL"
        );
    }

    #[test]
    fn open_adapter_hands_oracle_the_dsn() {
        // The DSN is read before any pool is created.
        let Err(err) = ready(open_adapter(&cfg_for("oracle", "x://h/db"), "not a url")) else {
            panic!("oracle opened");
        };
        assert_eq!(
            err.to_string(),
            "could not parse the connection string as a URL"
        );
    }
}
