//! The one configured connection, opened lazily so a database that happens
//! to be down never blocks startup, only the first tool call that needs it:
//! the port of the TypeScript build's src/connection.ts.

use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, bail};
use futures_util::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use crate::config::ResolvedConfig;
use crate::db::{DbAdapter, open_adapter};
use crate::dsn::{DsnFields, build_dsn};
use crate::js::js_trim;

/// Opens an adapter for a config and DSN: [`open_adapter`], or a stand-in
/// under test.
pub type Opener = Arc<
    dyn Fn(ResolvedConfig, String) -> BoxFuture<'static, Result<Arc<dyn DbAdapter>>> + Send + Sync,
>;

/// The configured connection with a lazily opened adapter.
pub struct Connection {
    cfg: ResolvedConfig,
    opener: Opener,
    /// The open adapter. Locked only for a moment and never across an await,
    /// so `close` never waits behind an open in progress.
    adapter: Mutex<Option<Arc<dyn DbAdapter>>>,
    /// Held while opening, so concurrent first calls open once.
    opening: tokio::sync::Mutex<()>,
}

impl Connection {
    /// A connection opened with [`open_adapter`].
    pub fn new(cfg: ResolvedConfig) -> Self {
        let opener: Opener =
            Arc::new(|cfg, dsn| Box::pin(async move { open_adapter(&cfg, &dsn).await }));
        Self::with_opener(cfg, opener)
    }

    pub fn with_opener(cfg: ResolvedConfig, opener: Opener) -> Self {
        Connection {
            cfg,
            opener,
            adapter: Mutex::new(None),
            opening: tokio::sync::Mutex::new(()),
        }
    }

    pub fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    /// The cached adapter, opened on first use. A failure is not cached: a
    /// database that was down is retried on the next call without restarting
    /// the server.
    pub async fn get(&self) -> Result<Arc<dyn DbAdapter>> {
        if let Some(adapter) = self.slot().clone() {
            return Ok(adapter);
        }
        let _opening = self.opening.lock().await;
        // Another call may have opened it while this one waited.
        if let Some(adapter) = self.slot().clone() {
            return Ok(adapter);
        }
        let dsn = self.resolve_dsn().await?;
        let adapter = (self.opener)(self.cfg.clone(), dsn).await?;
        *self.slot() = Some(adapter.clone());
        Ok(adapter)
    }

    /// The connection string: a full DSN from DB_DSN_CMD (e.g. the macOS
    /// Keychain) or DB_DSN verbatim, otherwise assembled from the discrete
    /// fields with the password possibly from DB_PASSWORD_CMD.
    pub async fn resolve_dsn(&self) -> Result<String> {
        let cfg = &self.cfg;
        if !cfg.dsn_cmd.is_empty() {
            return run_cmd(&cfg.dsn_cmd, &format!("dsn_cmd for {}", cfg.name)).await;
        }
        if !cfg.dsn.is_empty() {
            return Ok(cfg.dsn.clone());
        }

        let mut password = cfg.password.clone();
        if !cfg.password_cmd.is_empty() {
            password =
                run_cmd(&cfg.password_cmd, &format!("password_cmd for {}", cfg.name)).await?;
        }
        build_dsn(
            cfg.sql_driver,
            &DsnFields {
                host: cfg.host.clone(),
                port: cfg.port,
                user: cfg.user.clone(),
                password,
                database: cfg.database.clone(),
                oracle_sid: cfg.oracle_sid.clone(),
            },
        )
    }

    /// Closes the open adapter, if any. An open still in progress is not
    /// waited for.
    pub async fn close(&self) {
        let adapter = self.slot().take();
        if let Some(adapter) = adapter {
            adapter.close().await;
        }
    }

    fn slot(&self) -> MutexGuard<'_, Option<Arc<dyn DbAdapter>>> {
        self.adapter.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Node's execFile maxBuffer: the most either output stream may carry.
const MAX_BUFFER: usize = 1024 * 1024;

/// Runs a shell command and returns its stdout less any trailing run of
/// CR/LF, used to pull a secret (a password or a whole DSN) from the macOS
/// Keychain via `security`. A failure reads `{label}: {message}`, followed by
/// `: {stderr}` when the trimmed stderr is not empty.
pub async fn run_cmd(cmd: &str, label: &str) -> Result<String> {
    match exec_sh(cmd).await {
        Ok(stdout) => Ok(stdout.trim_end_matches(['\r', '\n']).to_owned()),
        Err(failure) => {
            let stderr = js_trim(&failure.stderr);
            if stderr.is_empty() {
                bail!("{label}: {}", failure.message)
            }
            bail!("{label}: {}: {stderr}", failure.message)
        }
    }
}

/// Why a command failed, in Node's words, and the stderr it had written.
struct ExecFailure {
    message: String,
    stderr: String,
}

/// Node's `execFile("/bin/sh", ["-c", cmd], { maxBuffer: 1 MiB })`: both
/// output streams decoded as UTF-8, lossily. The child's stdin is a pipe
/// that is never written to or closed, as Node left it.
async fn exec_sh(cmd: &str) -> Result<String, ExecFailure> {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ExecFailure {
            message: format!("spawn /bin/sh {}", spawn_error_code(&e)),
            stderr: String::new(),
        })?;
    let _stdin = child.stdin.take();
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        unreachable!("stdout and stderr are piped");
    };

    let mut out = Vec::new();
    let mut err = Vec::new();
    let overflow = read_both(&mut stdout, &mut stderr, &mut out, &mut err).await;
    if let Some(stream) = overflow {
        // Node killed the child and kept the output read so far.
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(ExecFailure {
            message: format!("{stream} maxBuffer length exceeded"),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        });
    }

    let stderr = String::from_utf8_lossy(&err).into_owned();
    match child.wait().await {
        Ok(status) if status.success() => Ok(String::from_utf8_lossy(&out).into_owned()),
        // A non-zero exit and a signal read the same.
        Ok(_) => Err(ExecFailure {
            message: format!("Command failed: /bin/sh -c {cmd}\n{stderr}"),
            stderr,
        }),
        Err(e) => Err(ExecFailure {
            message: e.to_string(),
            stderr,
        }),
    }
}

/// libuv's name for why a spawn failed, as Node reported it.
fn spawn_error_code(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "ENOENT".to_owned(),
        io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
        _ => e.to_string(),
    }
}

/// Reads both streams to their end into `out` and `err`. Stops early when
/// one would pass [`MAX_BUFFER`], keeping its first [`MAX_BUFFER`] bytes, and
/// names that stream.
async fn read_both(
    stdout: &mut (impl AsyncRead + Unpin),
    stderr: &mut (impl AsyncRead + Unpin),
    out: &mut Vec<u8>,
    err: &mut Vec<u8>,
) -> Option<&'static str> {
    let mut out_chunk = vec![0; 64 * 1024];
    let mut err_chunk = vec![0; 64 * 1024];
    let (mut out_open, mut err_open) = (true, true);
    while out_open || err_open {
        tokio::select! {
            read = stdout.read(&mut out_chunk), if out_open => match read {
                Ok(0) | Err(_) => out_open = false,
                Ok(n) => {
                    if !append_capped(out, &out_chunk[..n]) {
                        return Some("stdout");
                    }
                }
            },
            read = stderr.read(&mut err_chunk), if err_open => match read {
                Ok(0) | Err(_) => err_open = false,
                Ok(n) => {
                    if !append_capped(err, &err_chunk[..n]) {
                        return Some("stderr");
                    }
                }
            },
        }
    }
    None
}

/// Appends `chunk` to `buf` up to [`MAX_BUFFER`] bytes in all; false when
/// it did not all fit.
fn append_capped(buf: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let room = MAX_BUFFER - buf.len();
    if chunk.len() > room {
        buf.extend_from_slice(&chunk[..room]);
        return false;
    }
    buf.extend_from_slice(chunk);
    true
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::{anyhow, bail};

    use super::*;
    use crate::config::load_config;
    use crate::db::{QueryResult, SectionResult};

    const LABEL: &str = "dsn_cmd for default";

    /// The config for exactly these variables, so the ambient environment
    /// can't leak in.
    fn cfg(vars: &[(&str, &str)]) -> ResolvedConfig {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        load_config(|k| map.get(k).cloned()).unwrap()
    }

    async fn failure(cmd: &str) -> String {
        run_cmd(cmd, LABEL).await.unwrap_err().to_string()
    }

    // Every expected text below is what the TypeScript runCmd returned or
    // threw for the same command.

    #[tokio::test]
    async fn run_cmd_returns_stdout_without_its_trailing_line_breaks() {
        let run = |cmd| run_cmd(cmd, LABEL);
        assert_eq!(
            run("printf 'postgres://x\\r\\n\\r\\n'").await.unwrap(),
            "postgres://x"
        );
        assert_eq!(run("printf 'a\\nb\\n\\n'").await.unwrap(), "a\nb");
        assert_eq!(run("printf '  x  '").await.unwrap(), "  x  ");
        // Invalid UTF-8 is replaced, as Node's utf8 decoding does.
        assert_eq!(
            run("printf '\\377ok\\n\\nx\\r'").await.unwrap(),
            "\u{fffd}ok\n\nx"
        );
    }

    #[tokio::test]
    async fn a_failing_command_reports_node_s_message_and_its_trimmed_stderr() {
        assert_eq!(
            failure("echo oops >&2; exit 3").await,
            "dsn_cmd for default: Command failed: /bin/sh -c echo oops >&2; exit 3\noops\n: oops"
        );
        assert_eq!(
            failure("echo '  padded  ' >&2; exit 1").await,
            "dsn_cmd for default: Command failed: /bin/sh -c echo '  padded  ' >&2; exit 1\n  padded  \n: padded"
        );
    }

    #[tokio::test]
    async fn a_failing_command_without_stderr_reports_node_s_message_alone() {
        assert_eq!(
            failure("exit 4").await,
            "dsn_cmd for default: Command failed: /bin/sh -c exit 4\n"
        );
        assert_eq!(
            failure("kill -TERM $$").await,
            "dsn_cmd for default: Command failed: /bin/sh -c kill -TERM $$\n"
        );
    }

    #[tokio::test]
    async fn output_over_one_mebibyte_fails() {
        assert_eq!(
            failure("head -c 1048577 /dev/zero").await,
            "dsn_cmd for default: stdout maxBuffer length exceeded"
        );
        assert_eq!(
            failure("echo err >&2; head -c 2000000 /dev/zero").await,
            "dsn_cmd for default: stdout maxBuffer length exceeded: err"
        );
        // The stderr kept is the first mebibyte; NUL is not whitespace.
        let message = failure("head -c 1048577 /dev/zero >&2").await;
        let prefix = "dsn_cmd for default: stderr maxBuffer length exceeded: ";
        assert!(message.starts_with(prefix), "{}", &message[..80]);
        assert_eq!(message.len(), prefix.len() + 1024 * 1024);
    }

    #[tokio::test]
    async fn exactly_one_mebibyte_of_output_is_allowed() {
        let out = run_cmd("head -c 1048576 /dev/zero | tr '\\0' x", LABEL)
            .await
            .unwrap();
        assert_eq!(out.len(), 1024 * 1024);
    }

    #[tokio::test]
    async fn the_command_s_stdin_stays_open_as_node_left_it() {
        // Node's execFile gave the child a pipe it never wrote to or closed,
        // so a command that reads stdin waits.
        let read = run_cmd("cat", LABEL);
        let waited = tokio::time::timeout(Duration::from_millis(300), read).await;
        assert!(waited.is_err(), "cat saw the end of its input");
    }

    #[tokio::test]
    async fn resolve_dsn_uses_db_dsn_verbatim() {
        let conn = Connection::new(cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN", "postgres://u:p@h:5/db?sslmode=disable"),
        ]));
        assert_eq!(
            conn.resolve_dsn().await.unwrap(),
            "postgres://u:p@h:5/db?sslmode=disable"
        );
    }

    #[tokio::test]
    async fn resolve_dsn_runs_db_dsn_cmd() {
        let conn = Connection::new(cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_DSN_CMD", "echo postgres://from-cmd/db"),
        ]));
        assert_eq!(conn.resolve_dsn().await.unwrap(), "postgres://from-cmd/db");

        let failing = Connection::new(cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN_CMD", "exit 2")]));
        assert_eq!(
            failing.resolve_dsn().await.unwrap_err().to_string(),
            "dsn_cmd for default: Command failed: /bin/sh -c exit 2\n"
        );
    }

    #[tokio::test]
    async fn resolve_dsn_builds_from_the_fields_with_db_password_cmd() {
        let conn = Connection::new(cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_HOST", "h"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PASSWORD_CMD", "printf 'p@ss\\n'"),
        ]));
        assert_eq!(
            conn.resolve_dsn().await.unwrap(),
            "postgres://u:p%40ss@h:5432/d"
        );

        let failing = Connection::new(cfg(&[
            ("DB_DRIVER", "postgres"),
            ("DB_HOST", "h"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PASSWORD_CMD", "echo no >&2; exit 1"),
        ]));
        assert_eq!(
            failing.resolve_dsn().await.unwrap_err().to_string(),
            "password_cmd for default: Command failed: /bin/sh -c echo no >&2; exit 1\nno\n: no"
        );
    }

    #[tokio::test]
    async fn resolve_dsn_builds_from_the_fields_with_db_password() {
        let conn = Connection::new(cfg(&[
            ("DB_DRIVER", "sqlserver"),
            ("DB_HOST", "h"),
            ("DB_USER", "sa"),
            ("DB_NAME", "my db"),
            ("DB_PASSWORD", "x y"),
        ]));
        assert_eq!(
            conn.resolve_dsn().await.unwrap(),
            "sqlserver://sa:x%20y@h:1433?database=my+db"
        );
    }

    /// An adapter that only knows its config.
    struct Stub(ResolvedConfig);

    #[async_trait::async_trait]
    impl DbAdapter for Stub {
        fn cfg(&self) -> &ResolvedConfig {
            &self.0
        }
        async fn run_read(&self, _: &str) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn run_write(&self, _: &str) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn list_tables(&self, _: &str) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn describe_table(&self, _: &str, _: &str) -> Result<SectionResult> {
            bail!("unused")
        }
        async fn search_schema(&self, _: &str, _: &str, _: &str) -> Result<SectionResult> {
            bail!("unused")
        }
        async fn explain(&self, _: &str) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn probe(&self) -> Result<String> {
            bail!("unused")
        }
        async fn close(&self) {}
    }

    /// Counts an opener's calls and records the DSN each was given.
    #[derive(Default)]
    struct Calls {
        count: AtomicUsize,
        dsns: std::sync::Mutex<Vec<String>>,
    }

    /// An opener that fails its first `failures` calls.
    fn flaky_opener(failures: usize, calls: Arc<Calls>) -> Opener {
        Arc::new(move |cfg, dsn| {
            let call = calls.count.fetch_add(1, Ordering::SeqCst);
            calls.dsns.lock().unwrap().push(dsn);
            Box::pin(async move {
                if call < failures {
                    return Err(anyhow!("refused #{}", call + 1));
                }
                Ok(Arc::new(Stub(cfg)) as Arc<dyn DbAdapter>)
            })
        })
    }

    #[tokio::test]
    async fn get_retries_a_failed_open_and_then_reuses_the_adapter() {
        let calls = Arc::new(Calls::default());
        let conn = Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN", "postgres://h/d")]),
            flaky_opener(1, calls.clone()),
        );

        let Err(first) = conn.get().await else {
            panic!("the first open succeeded");
        };
        assert_eq!(first.to_string(), "refused #1");
        let second = conn.get().await.unwrap();
        let third = conn.get().await.unwrap();
        assert!(Arc::ptr_eq(&second, &third));
        assert_eq!(calls.count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *calls.dsns.lock().unwrap(),
            ["postgres://h/d", "postgres://h/d"]
        );
        assert_eq!(third.cfg().name, "default");
    }

    #[tokio::test]
    async fn a_failing_dsn_command_never_reaches_the_opener() {
        let calls = Arc::new(Calls::default());
        let conn = Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN_CMD", "exit 9")]),
            flaky_opener(0, calls.clone()),
        );
        let Err(err) = conn.get().await else {
            panic!("opened without a DSN");
        };
        assert_eq!(
            err.to_string(),
            "dsn_cmd for default: Command failed: /bin/sh -c exit 9\n"
        );
        assert_eq!(calls.count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn close_forgets_the_adapter_so_the_next_get_opens_again() {
        let calls = Arc::new(Calls::default());
        let conn = Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN", "postgres://h/d")]),
            flaky_opener(0, calls.clone()),
        );
        conn.close().await; // nothing open yet
        conn.get().await.unwrap();
        conn.close().await;
        conn.get().await.unwrap();
        assert_eq!(calls.count.load(Ordering::SeqCst), 2);
    }

    /// Shutdown must not hang on a DSN command or a database that never
    /// answers.
    #[tokio::test]
    async fn close_does_not_wait_for_an_open_in_progress() {
        let conn = Arc::new(Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN_CMD", "sleep 5; echo x")]),
            flaky_opener(0, Arc::default()),
        ));
        let opening = tokio::spawn({
            let conn = conn.clone();
            async move { conn.get().await.map(|_| ()) }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(1), conn.close())
            .await
            .expect("close waited for the open");
        opening.abort();
    }
}
