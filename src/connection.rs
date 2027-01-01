//! The one configured connection, opened lazily so a database that happens
//! to be down never blocks startup, only the first tool call that needs it,
//! and the runner for the commands its credentials may come from.

use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::future::BoxFuture;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::config::ResolvedConfig;
use crate::db::{DbAdapter, open_adapter};
use crate::drivers::SqlDriver;
use crate::dsn::{DsnFields, build_dsn};

/// Opens an adapter for a config and DSN: [`open_adapter`], or a stand-in
/// under test.
pub type Opener = Arc<
    dyn Fn(ResolvedConfig, String) -> BoxFuture<'static, Result<Arc<dyn DbAdapter>>> + Send + Sync,
>;

/// The longest [`Connection::close`] waits for an adapter to close, so a
/// database that stopped answering cannot hold up shutdown.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The error of a call whose open was under way when the connection closed.
const CLOSED_WHILE_OPENING: &str = "the connection was closed while it was being opened";

/// The configured connection with a lazily opened adapter.
pub struct Connection {
    cfg: ResolvedConfig,
    opener: Opener,
    /// The open adapter. Locked only for a moment and never across an await,
    /// so `close` never waits behind an open in progress.
    adapter: Mutex<Option<Arc<dyn DbAdapter>>>,
    /// Held while opening, so concurrent first calls open once.
    opening: tokio::sync::Mutex<()>,
    /// How many times `close` was called. Changed only with `adapter` locked,
    /// so an open that a close overtook can tell before it stores its adapter.
    closes: watch::Sender<u64>,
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
            closes: watch::Sender::new(0),
        }
    }

    pub fn cfg(&self) -> &ResolvedConfig {
        &self.cfg
    }

    /// The cached adapter, opened on first use. A failure is not cached: a
    /// database that was down is retried on the next call without restarting
    /// the server. Fails if [`Connection::close`] is called meanwhile; a call
    /// made after that opens again. Dropping the future abandons the open and
    /// kills a credential command still running.
    pub async fn get(&self) -> Result<Arc<dyn DbAdapter>> {
        let mut closes = self.closes.subscribe();
        let closes_before = *closes.borrow();
        if let Some(adapter) = self.slot().clone() {
            return Ok(adapter);
        }
        tokio::select! {
            // First, so an adapter that did open is never dropped unclosed.
            biased;
            opened = self.open(closes_before) => opened,
            _ = closes.changed() => bail!(CLOSED_WHILE_OPENING),
        }
    }

    /// Opens and caches the adapter, unless another call did so first or the
    /// connection has been closed since `closes_before` was read.
    async fn open(&self, closes_before: u64) -> Result<Arc<dyn DbAdapter>> {
        let _opening = self.opening.lock().await;
        // Another call may have opened it while this one waited.
        if let Some(adapter) = self.slot().clone() {
            return Ok(adapter);
        }
        let dsn = self.resolve_dsn().await?;
        let adapter = (self.opener)(self.cfg.clone(), dsn).await?;
        {
            let mut slot = self.slot();
            if *self.closes.borrow() == closes_before {
                *slot = Some(adapter.clone());
                return Ok(adapter);
            }
        }
        // Nothing would ever close an adapter stored after the close.
        close_adapter(&*adapter).await;
        bail!(CLOSED_WHILE_OPENING)
    }

    /// The connection string: a full DSN from DB_DSN_CMD (e.g. the macOS
    /// Keychain) or DB_DSN verbatim, otherwise assembled from the discrete
    /// fields with the password possibly from DB_PASSWORD_CMD.
    pub async fn resolve_dsn(&self) -> Result<String> {
        let cfg = &self.cfg;
        if !cfg.dsn_cmd.is_empty() {
            return self.run_secret_cmd(&cfg.dsn_cmd, "dsn_cmd").await;
        }
        if !cfg.dsn.is_empty() {
            return Ok(cfg.dsn.clone());
        }

        let password = if cfg.password_cmd.is_empty() {
            cfg.password.clone()
        } else {
            self.run_secret_cmd(&cfg.password_cmd, "password_cmd")
                .await?
        };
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

    async fn run_secret_cmd(&self, cmd: &str, setting: &str) -> Result<String> {
        let label = format!("{setting} for {}", self.cfg.name);
        run_cmd(cmd, &label, self.cfg.secret_timeout).await
    }

    /// Forgets `db` when `message`, the error a call on it gave, says the
    /// server rejected its credentials and they came from a command, so the
    /// next [`Connection::get`] runs the command again and picks up a rotated
    /// secret. Any other error, fixed credentials, or an adapter that has
    /// already been replaced leaves the connection as it is.
    ///
    /// Never retries the failed call: whether that is safe, above all for a
    /// write, is the caller's to decide. The adapter is dropped rather than
    /// closed, so other calls still running on it finish, and its connections
    /// close with the last of them.
    pub fn invalidate_on_auth_error(&self, db: &Arc<dyn DbAdapter>, message: &str) {
        let from_command = !self.cfg.dsn_cmd.is_empty() || !self.cfg.password_cmd.is_empty();
        if !from_command || !is_auth_failure(self.cfg.sql_driver, message) {
            return;
        }
        let mut slot = self.slot();
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, db))
        {
            *slot = None;
        }
    }

    /// Closes the open adapter, if any, and abandons an open in progress,
    /// whose callers get an error. Waits at most five seconds for shutdown.
    pub async fn close(&self) {
        let adapter = {
            let mut slot = self.slot();
            self.closes.send_modify(|closes| *closes += 1);
            slot.take()
        };
        if let Some(adapter) = adapter {
            close_adapter(&*adapter).await;
        }
    }

    fn slot(&self) -> MutexGuard<'_, Option<Arc<dyn DbAdapter>>> {
        self.adapter.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn close_adapter(adapter: &dyn DbAdapter) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, adapter.close()).await;
}

/// Whether an adapter's error message is the server refusing a login because
/// of its credentials. Matches only the start of the message, where the
/// server's own wording is, so a statement's error that quotes such text does
/// not count.
fn is_auth_failure(driver: SqlDriver, message: &str) -> bool {
    // A catalog call puts the name of the section that failed in front.
    let message = match message.split_once(": ") {
        Some((key, rest)) if key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') => rest,
        _ => message,
    };
    let starts_with_any = |prefixes: &[&str]| prefixes.iter().any(|p| message.starts_with(p));
    match driver {
        // PAM is how Amazon RDS reports an expired IAM token.
        SqlDriver::Pgx => starts_with_any(&[
            "password authentication failed for user ",
            "PAM authentication failed for user ",
            "LDAP authentication failed for user ",
            "RADIUS authentication failed for user ",
        ]),
        SqlDriver::SqlServer => starts_with_any(&["Login failed for user "]),
        // Invalid credentials and an expired password. ORA-02063 marks an
        // error from the far side of a database link, whose login is not ours.
        SqlDriver::Oracle => {
            starts_with_any(&["ORA-01017", "ORA-28001"]) && !message.contains("ORA-02063")
        }
    }
}

/// The most a credential command may print.
const MAX_SECRET_BYTES: usize = 1024 * 1024;

/// Runs a shell command and returns its stdout less any trailing line breaks:
/// how a password or a whole DSN is read from a secret manager such as the
/// macOS Keychain.
///
/// The command cannot ask for anything: its stdin is empty and it has no
/// terminal. It is killed, with the processes it started, once `timeout`
/// passes or the future is dropped.
///
/// An error names only `label` and what went wrong. The command may have a
/// secret in it and its output may be one, stderr included, so none of them
/// is ever shown.
async fn run_cmd(cmd: &str, label: &str, timeout: Duration) -> Result<String> {
    match tokio::time::timeout(timeout, read_secret(cmd)).await {
        Ok(Ok(secret)) => Ok(secret),
        Ok(Err(reason)) => bail!("{label}: {reason}"),
        Err(_) => bail!(
            "{label}: the command timed out after {}",
            humantime::format_duration(timeout)
        ),
    }
}

/// Runs the command to its end. An error is a reason safe to show.
async fn read_secret(cmd: &str) -> Result<String, String> {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and the closure does not allocate.
    unsafe {
        // A session of its own: no terminal to prompt on, and a process group
        // that can be killed as a whole.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| format!("the command could not be started ({})", e.kind()))?;
    let mut child = KillOnDrop(child);

    let mut out = Vec::new();
    if let Some(stdout) = child.0.stdout.take() {
        // One byte past the limit is what tells too much from just enough.
        stdout
            .take(MAX_SECRET_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .await
            .map_err(|e| format!("the command's output could not be read ({})", e.kind()))?;
    }
    if out.len() > MAX_SECRET_BYTES {
        return Err("the command printed more than 1 MiB".to_owned());
    }
    let status = child
        .0
        .wait()
        .await
        .map_err(|e| format!("the command could not be waited for ({})", e.kind()))?;
    if !status.success() {
        // "exit status: 3" or "signal: 15 (SIGTERM)".
        return Err(format!(
            "the command failed ({status}); run it in a terminal to see why"
        ));
    }
    let secret =
        String::from_utf8(out).map_err(|_| "the command's output is not UTF-8".to_owned())?;
    let secret = secret.trim_end_matches(['\r', '\n']);
    if secret.is_empty() {
        return Err("the command printed nothing".to_owned());
    }
    Ok(secret.to_owned())
}

/// A session leader that is killed with its whole process group when dropped
/// before it was waited for. Tokio reaps it afterwards.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // The id is None once the child was waited for, and until then the
        // system cannot give it to another process or group.
        #[cfg(unix)]
        if let Some(pid) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: killpg only takes integers.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::{anyhow, bail};

    use super::*;
    use crate::config::load_config;
    use crate::db::{ExecutionOptions, QueryResult, SectionResult};
    use crate::permissions::StatementPlan;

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

    /// Long enough never to pass while a test's command runs.
    const AMPLE: Duration = Duration::from_secs(30);

    async fn run(cmd: &str) -> Result<String> {
        run_cmd(cmd, LABEL, AMPLE).await
    }

    async fn failure(cmd: &str) -> String {
        run(cmd).await.unwrap_err().to_string()
    }

    #[tokio::test]
    async fn run_cmd_returns_stdout_without_its_trailing_line_breaks() {
        assert_eq!(
            run("printf 'postgres://x\\r\\n\\r\\n'").await.unwrap(),
            "postgres://x"
        );
        assert_eq!(run("printf 'a\\nb\\n\\n'").await.unwrap(), "a\nb");
        assert_eq!(run("printf '  x  '").await.unwrap(), "  x  ");
        // What a command that succeeds writes to stderr is ignored.
        assert_eq!(run("echo warning >&2; echo x").await.unwrap(), "x");
    }

    #[tokio::test]
    async fn a_failing_command_reports_only_how_it_ended() {
        assert_eq!(
            failure("echo hunter2; echo hunter3 >&2; exit 3").await,
            "dsn_cmd for default: the command failed (exit status: 3); run it in a terminal to see why"
        );
        let killed = failure("kill -TERM $$").await;
        assert!(
            killed.contains("the command failed (signal: 15"),
            "{killed}"
        );
    }

    #[tokio::test]
    async fn output_that_cannot_be_a_secret_fails_without_being_shown() {
        for cmd in ["true", "echo; echo"] {
            assert_eq!(
                failure(cmd).await,
                "dsn_cmd for default: the command printed nothing",
                "{cmd}"
            );
        }
        assert_eq!(
            failure("printf 'hunter2\\377'").await,
            "dsn_cmd for default: the command's output is not UTF-8"
        );
    }

    #[tokio::test]
    async fn at_most_one_mebibyte_of_output_is_allowed() {
        let most = run("head -c 1048576 /dev/zero | tr '\\0' x").await.unwrap();
        assert_eq!(most.len(), 1024 * 1024);
        // `yes` never ends, so this also shows that reading stops there.
        for cmd in ["head -c 1048577 /dev/zero", "yes"] {
            assert_eq!(
                failure(cmd).await,
                "dsn_cmd for default: the command printed more than 1 MiB",
                "{cmd}"
            );
        }
    }

    #[tokio::test]
    async fn a_command_cannot_wait_for_input() {
        assert_eq!(run("cat; echo done").await.unwrap(), "done");
        // Opening the terminal fails at once rather than prompting on it.
        assert_eq!(
            run("(read x </dev/tty) 2>/dev/null || echo no terminal")
                .await
                .unwrap(),
            "no terminal"
        );
    }

    /// A command that starts a process of its own, writes its id to `file`
    /// and then runs `rest`.
    fn with_child(file: &std::path::Path, rest: &str) -> String {
        format!("sleep 60 & echo $! > '{}'; {rest}", file.display())
    }

    /// Waits for `file` to hold a process id.
    async fn child_pid(file: &std::path::Path) -> libc::pid_t {
        for _ in 0..500 {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            if let Some(pid) = text.strip_suffix('\n') {
                return pid.parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the command never started its child");
    }

    async fn assert_dies(pid: libc::pid_t) {
        for _ in 0..500 {
            // SAFETY: signal 0 only checks that the process exists.
            if unsafe { libc::kill(pid, 0) } == -1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("process {pid} is still running");
    }

    #[tokio::test]
    async fn a_timeout_kills_the_command_and_its_children() {
        let dir = tempfile::tempdir().unwrap();
        // The shell waits in one case; in the other it has exited and only
        // its child still holds stdout open.
        for (name, rest) in [("waiting", "wait"), ("exited", "echo hunter2")] {
            let file = dir.path().join(name);
            let cmd = with_child(&file, rest);
            let message = run_cmd(&cmd, LABEL, Duration::from_secs(1))
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                message, "dsn_cmd for default: the command timed out after 1s",
                "{name}"
            );
            assert_dies(child_pid(&file).await).await;
        }
    }

    #[tokio::test]
    async fn cancelling_kills_the_command_and_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let cmd = with_child(&file, "wait");
        let pid = tokio::select! {
            ended = run(&cmd) => panic!("the command ended: {ended:?}"),
            pid = child_pid(&file) => pid,
        };
        assert_dies(pid).await;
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
            "dsn_cmd for default: the command failed (exit status: 2); run it in a terminal to see why"
        );
    }

    #[tokio::test]
    async fn resolve_dsn_gives_up_after_the_secret_timeout() {
        let mut cfg = cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN_CMD", "sleep 60")]);
        cfg.secret_timeout = Duration::from_millis(50);
        assert_eq!(
            Connection::new(cfg)
                .resolve_dsn()
                .await
                .unwrap_err()
                .to_string(),
            "dsn_cmd for default: the command timed out after 50ms"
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
            "password_cmd for default: the command failed (exit status: 1); run it in a terminal to see why"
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

    /// An adapter that only knows its config and counts its closes.
    struct Stub {
        cfg: ResolvedConfig,
        calls: Arc<Calls>,
    }

    #[async_trait::async_trait]
    impl DbAdapter for Stub {
        fn cfg(&self) -> &ResolvedConfig {
            &self.cfg
        }
        async fn execute(
            &self,
            _: &str,
            _: &StatementPlan,
            _: &ExecutionOptions,
        ) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn list_schemas(&self) -> Result<QueryResult> {
            bail!("unused")
        }
        async fn relationships(&self) -> Result<QueryResult> {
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
        async fn close(&self) {
            self.calls.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Counts an opener's calls and its adapters' closes, and records the DSN
    /// each call was given.
    #[derive(Default)]
    struct Calls {
        count: AtomicUsize,
        closed: AtomicUsize,
        dsns: std::sync::Mutex<Vec<String>>,
    }

    /// An opener that fails its first `failures` calls.
    fn flaky_opener(failures: usize, calls: Arc<Calls>) -> Opener {
        Arc::new(move |cfg, dsn| {
            let call = calls.count.fetch_add(1, Ordering::SeqCst);
            calls.dsns.lock().unwrap().push(dsn);
            let calls = calls.clone();
            Box::pin(async move {
                if call < failures {
                    return Err(anyhow!("refused #{}", call + 1));
                }
                Ok(Arc::new(Stub { cfg, calls }) as Arc<dyn DbAdapter>)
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
            "dsn_cmd for default: the command failed (exit status: 9); run it in a terminal to see why"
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
        assert_eq!(calls.closed.load(Ordering::SeqCst), 1);
        conn.get().await.unwrap();
        assert_eq!(calls.count.load(Ordering::SeqCst), 2);
    }

    /// Shutdown must not hang on a DSN command, nor leave it running.
    #[tokio::test]
    async fn close_abandons_a_dsn_command_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let cmd = with_child(&file, "wait");
        let calls = Arc::new(Calls::default());
        let conn = Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN_CMD", &cmd)]),
            flaky_opener(0, calls.clone()),
        );
        // The second call is waiting for the first one's open.
        let (first, second, pid) = tokio::join!(conn.get(), conn.get(), async {
            let pid = child_pid(&file).await;
            conn.close().await;
            pid
        });
        for got in [first, second] {
            assert_eq!(got.err().unwrap().to_string(), CLOSED_WHILE_OPENING);
        }
        assert_dies(pid).await;
        assert_eq!(calls.count.load(Ordering::SeqCst), 0);
    }

    /// An open that completes just as the connection closes must neither be
    /// cached nor left open.
    #[tokio::test]
    async fn an_adapter_opened_during_a_close_is_closed() {
        let calls = Arc::new(Calls::default());
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = Mutex::new(Some(released));
        let open = flaky_opener(0, calls.clone());
        let conn = Connection::with_opener(
            cfg(&[("DB_DRIVER", "postgres"), ("DB_DSN", "postgres://h/d")]),
            Arc::new(move |cfg, dsn| {
                let opened = open(cfg, dsn);
                let released = released.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(released) = released {
                        released.await.unwrap();
                    }
                    opened.await
                })
            }),
        );
        // Both the release and the close happen before `get` is polled again.
        let (got, ()) = tokio::join!(conn.get(), async {
            release.send(()).unwrap();
            conn.close().await;
        });
        assert_eq!(got.err().unwrap().to_string(), CLOSED_WHILE_OPENING);
        assert_eq!(calls.closed.load(Ordering::SeqCst), 1);

        conn.get().await.unwrap();
        assert_eq!(calls.count.load(Ordering::SeqCst), 2);
        assert_eq!(calls.closed.load(Ordering::SeqCst), 1);
    }

    const PG_AUTH: &str = "password authentication failed for user \"u\"";

    #[tokio::test]
    async fn an_auth_failure_runs_the_secret_command_again_on_the_next_get() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("dsn");
        std::fs::write(&secret, "postgres://old").unwrap();
        let calls = Arc::new(Calls::default());
        let conn = Connection::with_opener(
            cfg(&[
                ("DB_DRIVER", "postgres"),
                ("DB_DSN_CMD", &format!("cat '{}'", secret.display())),
            ]),
            flaky_opener(0, calls.clone()),
        );
        let old = conn.get().await.unwrap();
        std::fs::write(&secret, "postgres://new").unwrap();

        conn.invalidate_on_auth_error(&old, "relation \"t\" does not exist");
        assert!(Arc::ptr_eq(&old, &conn.get().await.unwrap()));

        conn.invalidate_on_auth_error(&old, PG_AUTH);
        assert_eq!(calls.count.load(Ordering::SeqCst), 1, "nothing is retried");
        let new = conn.get().await.unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(
            *calls.dsns.lock().unwrap(),
            ["postgres://old", "postgres://new"]
        );
        // Calls still running on the old adapter can finish.
        assert_eq!(calls.closed.load(Ordering::SeqCst), 0);

        // A late failure of the old adapter says nothing about the new one.
        conn.invalidate_on_auth_error(&old, PG_AUTH);
        assert!(Arc::ptr_eq(&new, &conn.get().await.unwrap()));
    }

    #[tokio::test]
    async fn an_auth_failure_invalidates_only_credentials_from_a_command() {
        let fields = [
            ("DB_DRIVER", "postgres"),
            ("DB_HOST", "h"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
        ];
        let cases = [
            (("DB_PASSWORD_CMD", "echo p"), true),
            (("DB_PASSWORD", "p"), false),
        ];
        for (password, invalidated) in cases {
            let conn = Connection::with_opener(
                cfg(&[&fields[..], &[password]].concat()),
                flaky_opener(0, Arc::default()),
            );
            let db = conn.get().await.unwrap();
            conn.invalidate_on_auth_error(&db, PG_AUTH);
            let again = conn.get().await.unwrap();
            assert_eq!(!Arc::ptr_eq(&db, &again), invalidated, "{password:?}");
        }
    }

    #[test]
    fn only_a_refused_login_is_an_auth_failure() {
        use SqlDriver::{Oracle, Pgx, SqlServer};
        let cases = [
            (Pgx, PG_AUTH, true),
            (
                Pgx,
                "columns: password authentication failed for user \"u\"",
                true,
            ),
            (Pgx, "PAM authentication failed for user \"u\"", true),
            (Pgx, "permission denied for table t", false),
            (Pgx, "role \"u\" does not exist", false),
            (
                Pgx,
                "invalid input syntax for type integer: \"password authentication failed for user \"",
                false,
            ),
            (Pgx, "Login failed for user 'sa'.", false),
            (SqlServer, "Login failed for user 'sa'.", true),
            (SqlServer, "tables: Login failed for user 'sa'.", true),
            (
                SqlServer,
                "Cannot open database \"d\" requested by the login. The login failed.",
                false,
            ),
            (
                SqlServer,
                "Conversion failed when converting the varchar value 'Login failed for user ' to data type int.",
                false,
            ),
            (
                Oracle,
                "ORA-01017: invalid credential or not authorized; logon denied",
                true,
            ),
            (Oracle, "ORA-28001: the password has expired", true),
            (
                Oracle,
                "ORA-01017: invalid username/password; logon denied\nORA-02063: preceding line from LINK",
                false,
            ),
            (Oracle, "ORA-20001: ORA-01017", false),
            (Oracle, "ORA-00942: table or view does not exist", false),
            (Oracle, "", false),
        ];
        for (driver, message, want) in cases {
            assert_eq!(is_auth_failure(driver, message), want, "{message}");
        }
    }
}
