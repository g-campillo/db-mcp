//! The `keychain` commands: add, update, list, rename, test and delete stored
//! connections. Each works on a [`SecretStore`] (the macOS login Keychain when
//! run) and connection tests go through a [`Prober`], so tests use in-memory
//! stand-ins without touching the real Keychain.

use anyhow::{Result, anyhow, bail};

use super::logger::Console;
use super::probe::{Prober, probe_config, report_probe};
use super::prompt::Prompter;
use crate::drivers::{DRIVER_CHOICES, DriverInfo, SqlDriver, resolve_driver};
use crate::dsn::{
    DsnFields, DsnParts, build_dsn_with_options, driver_from_dsn, mssql_instance, parse_dsn,
    parse_query_options,
};
use crate::keychain::valid_conn_name;
use crate::permissions::parse_perms;

const TLS_CHOICES: [&str; 3] = ["disable", "require", "no-verify"];

/// Where connection secrets are stored, by connection name.
pub trait SecretStore {
    /// Whether an item exists (metadata-only when possible).
    fn exists(&self, name: &str) -> Result<bool>;
    /// The stored DSN, `Ok(None)` when missing, or `Err` on store failure.
    fn read(&self, name: &str) -> Result<Option<String>>;
    /// Stores `dsn` under `name`, replacing what was there.
    fn write(&self, name: &str, dsn: &str) -> Result<()>;
    fn delete(&self, name: &str) -> Result<()>;
    /// The stored names, sorted.
    fn list(&self) -> Result<Vec<String>>;
    fn rename(&self, from: &str, to: &str) -> Result<()>;
}

/// The macOS login Keychain.
pub struct MacKeychain;

impl SecretStore for MacKeychain {
    fn exists(&self, name: &str) -> Result<bool> {
        crate::keychain::connection_exists(name)
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        crate::keychain::read_connection(name)
    }

    fn write(&self, name: &str, dsn: &str) -> Result<()> {
        crate::keychain::write_connection(name, dsn)
    }

    fn delete(&self, name: &str) -> Result<()> {
        crate::keychain::delete_connection(name)
    }

    fn list(&self) -> Result<Vec<String>> {
        crate::keychain::list_connections()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        crate::keychain::rename_connection(from, to)
    }
}

/// Non-secret fields and preserved options parsed from an existing stored DSN
/// for `keychain update`.
struct ExistingConnection {
    info: DriverInfo,
    parts: DsnParts,
    raw_options: Vec<(String, String)>,
}

fn parse_existing(dsn: &str) -> Option<ExistingConnection> {
    let info = driver_from_dsn(dsn)?;
    let parts = parse_dsn(info.sql_driver, dsn).ok()?;
    let raw_options = parse_query_options(dsn).ok()?;
    Some(ExistingConnection {
        info,
        parts,
        raw_options,
    })
}

/// `keychain add` and `keychain update`: prompts for connection settings
/// (prefilling non-secret fields on update and allowing blank password to keep
/// the current secret), offers to test the connection, stores the DSN, and
/// prints a validated `.mcp.json` snippet including `DB_LABEL`.
pub fn store_connection(
    store: &dyn SecretStore,
    prober: &dyn Prober,
    p: &mut Prompter,
    c: &mut Console,
    preset: Option<&str>,
    is_update: bool,
) -> Result<()> {
    let name = match given(preset) {
        Some(name) => name.to_owned(),
        None if is_update => pick_connection(store, p, c)?,
        None => p.required(c, "Connection name (stored as db-mcp/<name>)")?,
    };
    if !valid_conn_name(&name) {
        bail!("invalid name: use letters, digits, dot, dash or underscore only");
    }

    let existing = if is_update {
        let Some(existing_dsn) = store.read(&name)? else {
            bail!("no stored connection named \"{name}\" (list them with: db-mcp keychain list)");
        };
        match parse_existing(&existing_dsn) {
            Some(parsed) => Some(parsed),
            None => {
                c.warn("existing connection string could not be parsed; prompting for all fields");
                None
            }
        }
    } else {
        if store.exists(&name)? {
            bail!("\"{name}\" already exists — use: db-mcp keychain update {name}");
        }
        None
    };

    let default_driver = existing.as_ref().map(|e| e.info.display_name);
    let driver = p.choice_with_default(c, "Database type", &DRIVER_CHOICES, default_driver)?;
    let info = resolve_driver(&driver).ok_or_else(|| anyhow!("unknown driver"))?;

    let same_driver = existing
        .as_ref()
        .filter(|e| e.info.sql_driver == info.sql_driver);

    let host_default = existing
        .as_ref()
        .map(|e| e.parts.host.as_str())
        .filter(|s| !s.is_empty());
    let host = p.required_with_default(c, "Host", host_default)?;

    let mut sqlserver_instance = String::new();
    let port = if info.sql_driver == SqlDriver::SqlServer {
        let existing_instance = same_driver.and_then(|e| mssql_instance(&e.parts));
        sqlserver_instance = if let Some(prev) = existing_instance {
            let entered = p.text(
                c,
                "SQL Server instance (leave blank to keep, '-' to clear)",
                Some(prev),
            );
            p.fail_if_ended()?;
            if entered == "-" {
                String::new()
            } else {
                entered
            }
        } else {
            let entered = p.text(c, "SQL Server instance (leave blank to use a port)", None);
            p.fail_if_ended()?;
            entered
        };
        if sqlserver_instance.is_empty() {
            let default_port = same_driver
                .map(|e| e.parts.port)
                .filter(|&port| port != 0)
                .unwrap_or(info.default_port);
            p.port(c, default_port)?
        } else {
            0
        }
    } else {
        let default_port = same_driver
            .map(|e| e.parts.port)
            .filter(|&port| port != 0)
            .unwrap_or(info.default_port);
        p.port(c, default_port)?
    };

    let user_default = existing
        .as_ref()
        .map(|e| e.parts.user.as_str())
        .filter(|s| !s.is_empty());
    let user = p.required_with_default(c, "User", user_default)?;

    // Never display or prefill the existing password.
    // Never offer an existing credential to a different server or user.
    let same_target = same_driver.filter(|e| {
        let previous_port = if e.parts.port == 0 && mssql_instance(&e.parts).is_none() {
            info.default_port
        } else {
            e.parts.port
        };
        e.parts.host == host
            && e.parts.user == user
            && previous_port == port
            && mssql_instance(&e.parts).unwrap_or_default() == sqlserver_instance
    });
    let password = if let Some(prev) = same_target {
        let entered = p.password(c, "Password (leave blank to keep current)")?;
        if entered.is_empty() {
            prev.parts.password.clone()
        } else {
            entered
        }
    } else {
        p.password(c, "Password")?
    };

    let mut database = String::new();
    let mut oracle_sid = String::new();
    if info.sql_driver == SqlDriver::Oracle {
        let existing_service = same_driver
            .map(|e| e.parts.database.as_str())
            .filter(|s| !s.is_empty());
        let existing_sid = same_driver
            .map(|e| e.parts.oracle_sid.as_str())
            .filter(|s| !s.is_empty());
        if let Some(prev_svc) = existing_service {
            let entered = p.text(
                c,
                "Oracle service name (leave blank to keep, '-' to connect by SID)",
                Some(prev_svc),
            );
            p.fail_if_ended()?;
            if entered == "-" {
                oracle_sid = p.required_with_default(c, "Oracle SID", existing_sid)?;
            } else {
                database = entered;
            }
        } else {
            let service = p.text(
                c,
                "Oracle service name (leave blank to connect by SID)",
                None,
            );
            p.fail_if_ended()?;
            if service.is_empty() {
                oracle_sid = p.required_with_default(c, "Oracle SID", existing_sid)?;
            } else {
                database = service;
            }
        }
    } else {
        let db_default = same_driver
            .map(|e| e.parts.database.as_str())
            .filter(|s| !s.is_empty());
        database = p.required_with_default(c, "Database", db_default)?;
    }

    let options = build_options(info.sql_driver, same_driver, &sqlserver_instance, p, c)?;

    let fields = DsnFields {
        host,
        port,
        user,
        password,
        database,
        oracle_sid,
    };
    let dsn = build_dsn_with_options(info.sql_driver, &fields, &options)?;

    // Catch bad credentials here rather than the next time an agent runs a query.
    let should_test = p.yes_no(c, "Test this connection before storing?", true);
    p.fail_if_ended()?;
    if should_test {
        let result = prober.probe(&probe_config(info), &dsn);
        report_probe(c, &result);
        if !result.ok && !p.yes_no(c, "Store it anyway?", false) {
            c.warn("Nothing was stored.");
            return Ok(());
        }
    }

    let perms = p.validated(
        c,
        "Permissions for the .mcp.json snippet (not stored in Keychain)",
        Some("read"),
        |answer| {
            let parsed = parse_perms(answer)?;
            Ok(parsed
                .iter()
                .map(|op| op.as_str())
                .collect::<Vec<_>>()
                .join(","))
        },
    )?;

    store.write(&name, &dsn)?;
    if store.read(&name)?.as_deref() != Some(dsn.as_str()) {
        bail!("Keychain write could not be verified; check the entry before using it");
    }
    c.plain("");
    let verb = if is_update { "Updated" } else { "Stored" };
    c.success(&format!("{verb} db-mcp/{name} in the login Keychain."));
    print_snippet(c, &driver, &perms, &name);
    Ok(())
}

/// Prompts for driver-specific TLS options and merges them with any extra
/// query options preserved from an existing DSN on update.
fn build_options(
    driver: SqlDriver,
    same_driver: Option<&ExistingConnection>,
    sqlserver_instance: &str,
    p: &mut Prompter,
    c: &mut Console,
) -> Result<Vec<(String, String)>> {
    match driver {
        SqlDriver::Pgx => {
            let existing_tls = same_driver.map(|e| pg_tls_choice(&e.raw_options));
            let default_tls = existing_tls.unwrap_or("disable");
            let chosen = p.choice_with_default(c, "TLS mode", &TLS_CHOICES, Some(default_tls))?;
            if let Some(prev) = same_driver
                && existing_tls == Some(chosen.as_str())
            {
                return Ok(prev.raw_options.clone());
            }
            let mut out: Vec<(String, String)> = same_driver
                .map(|e| {
                    e.raw_options
                        .iter()
                        .filter(|(k, _)| k != "ssl" && k != "sslmode")
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            match chosen.as_str() {
                "require" => out.push(("sslmode".to_owned(), "require".to_owned())),
                "no-verify" => out.push(("sslmode".to_owned(), "no-verify".to_owned())),
                _ => {}
            }
            Ok(out)
        }
        SqlDriver::SqlServer => {
            let existing_tls = same_driver.map(|e| mssql_tls_choice(&e.parts));
            let default_tls = existing_tls.unwrap_or("disable");
            let chosen = p.choice_with_default(c, "TLS mode", &TLS_CHOICES, Some(default_tls))?;

            let mut out = Vec::new();
            if !sqlserver_instance.is_empty() {
                out.push(("instance".to_owned(), sqlserver_instance.to_owned()));
            }

            let preserve_tls = same_driver.is_some() && existing_tls == Some(chosen.as_str());
            if !preserve_tls {
                match chosen.as_str() {
                    "require" => out.push(("encrypt".to_owned(), "true".to_owned())),
                    "no-verify" => {
                        out.push(("encrypt".to_owned(), "true".to_owned()));
                        out.push(("trustservercertificate".to_owned(), "true".to_owned()));
                    }
                    _ => {}
                }
            }

            if let Some(prev) = same_driver {
                for (k, v) in &prev.raw_options {
                    let lower = k.to_ascii_lowercase();
                    if matches!(lower.as_str(), "database" | "instance" | "instancename") {
                        continue;
                    }
                    if !preserve_tls
                        && matches!(lower.as_str(), "encrypt" | "trustservercertificate")
                    {
                        continue;
                    }
                    out.push((k.clone(), v.clone()));
                }
            }
            Ok(out)
        }
        SqlDriver::Oracle => Ok(same_driver
            .map(|e| {
                e.raw_options
                    .iter()
                    .filter(|(k, _)| !k.eq_ignore_ascii_case("sid"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()),
    }
}

/// Maps existing Postgres `ssl`/`sslmode` options to one of [`TLS_CHOICES`],
/// matching `src/db/postgres.rs` semantics.
fn pg_tls_choice(raw_options: &[(String, String)]) -> &'static str {
    let mut ssl: Option<&str> = None;
    let mut sslmode: Option<&str> = None;
    for (k, v) in raw_options {
        if k == "ssl" {
            ssl = Some(v.as_str());
        } else if k == "sslmode" {
            sslmode = Some(v.as_str());
        }
    }
    match (sslmode.filter(|m| !m.is_empty()), ssl) {
        (Some("disable"), _) => "disable",
        (Some("no-verify"), _) => "no-verify",
        (Some(_), _) => "require",
        (None, None | Some("" | "0")) => "disable",
        (None, Some("no-verify")) => "no-verify",
        (None, Some(_)) => "require",
    }
}

/// Maps existing SQL Server `encrypt`/`trustservercertificate` options to one
/// of [`TLS_CHOICES`], matching `src/db/mssql.rs` semantics.
fn mssql_tls_choice(parts: &DsnParts) -> &'static str {
    let is_true = |key: &str| {
        parts.options.get(key).is_some_and(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "strict"
            )
        })
    };
    if !is_true("encrypt") {
        "disable"
    } else if is_true("trustservercertificate") {
        "no-verify"
    } else {
        "require"
    }
}

/// `keychain list`
pub fn list_stored(store: &dyn SecretStore, c: &mut Console) -> Result<()> {
    let names = store.list()?;
    if names.is_empty() {
        c.info("no db-mcp connections stored (add one with: db-mcp keychain add)");
        return Ok(());
    }
    for name in names {
        c.plain(&format!("  {name}"));
    }
    Ok(())
}

/// `keychain rename [old] [new]`: picks the connection and asks for the new
/// name when they are not given.
pub fn rename_stored(
    store: &dyn SecretStore,
    p: &mut Prompter,
    c: &mut Console,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<()> {
    let old_name = match given(from) {
        Some(name) => name.to_owned(),
        None => pick_connection(store, p, c)?,
    };
    let new_name = match given(to) {
        Some(name) => name.to_owned(),
        None => p.required(c, "New name")?,
    };
    store.rename(&old_name, &new_name)?;
    c.success(&format!("Renamed db-mcp/{old_name} to db-mcp/{new_name}."));
    c.plain("");
    c.info("Update the project's .mcp.json to point at the new name:");
    c.snippet(&[
        &format!("\"DB_LABEL\": \"{new_name}\","),
        &format!(
            "\"DB_DSN_CMD\": \"/usr/bin/security find-generic-password -s db-mcp/{new_name} -w\""
        ),
    ]);
    Ok(())
}

/// `keychain delete [name]`: picks the connection when none is named, and
/// deletes nothing unless the user confirms.
pub fn delete_stored(
    store: &dyn SecretStore,
    p: &mut Prompter,
    c: &mut Console,
    name: Option<&str>,
) -> Result<()> {
    let target = match given(name) {
        Some(name) => name.to_owned(),
        None => pick_connection(store, p, c)?,
    };
    if !valid_conn_name(&target) {
        bail!("invalid name \"{target}\": use letters, digits, dot, dash or underscore only");
    }
    if !store.exists(&target)? {
        bail!("no stored connection named \"{target}\"");
    }
    if !p.yes_no(c, &format!("Delete db-mcp/{target}?"), false) {
        c.warn("Nothing was deleted.");
        return Ok(());
    }
    store.delete(&target)?;
    c.success(&format!("Deleted db-mcp/{target}."));
    Ok(())
}

/// `keychain test [name]`: probes a stored connection, picking one when none
/// is named. `Ok(false)` means the probe failed, which exits 1.
pub fn test_stored(
    store: &dyn SecretStore,
    prober: &dyn Prober,
    p: &mut Prompter,
    c: &mut Console,
    name: Option<&str>,
) -> Result<bool> {
    let target = match given(name) {
        Some(name) => name.to_owned(),
        None => pick_connection(store, p, c)?,
    };
    if !valid_conn_name(&target) {
        bail!("invalid name \"{target}\": use letters, digits, dot, dash or underscore only");
    }
    let Some(dsn) = store.read(&target)? else {
        bail!("no stored connection named \"{target}\" (list them with: db-mcp keychain list)");
    };
    let info = match driver_from_dsn(&dsn) {
        Some(info) => info,
        None => {
            let driver = p.choice(c, "Database type", &DRIVER_CHOICES)?;
            resolve_driver(&driver).ok_or_else(|| anyhow!("unknown driver"))?
        }
    };

    let result = prober.probe(&probe_config(info), &dsn);
    report_probe(c, &result);
    Ok(result.ok)
}

/// A name given on the command line; an empty string counts as omitted.
fn given(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.is_empty())
}

/// Lists the stored connections and returns the one the user picks, by its
/// 1-based number in the list or by exact name.
fn pick_connection(store: &dyn SecretStore, p: &mut Prompter, c: &mut Console) -> Result<String> {
    let names = store.list()?;
    if names.is_empty() {
        bail!("no db-mcp connections stored yet (add one with: db-mcp keychain add)");
    }
    c.info("Stored connections:");
    for (i, name) in names.iter().enumerate() {
        c.plain(&format!("    {}) {name}", i + 1));
    }
    let selection = p.required(c, "Select a connection (number or name)")?;
    if let Ok(n) = selection.parse::<usize>()
        && (1..=names.len()).contains(&n)
    {
        return Ok(names[n - 1].clone());
    }
    if names.contains(&selection) {
        return Ok(selection);
    }
    bail!("no such connection")
}

/// The env block to copy into a project's `.mcp.json`.
fn print_snippet(c: &mut Console, driver: &str, perms: &str, name: &str) {
    c.plain("");
    c.info("Add this to the project's .mcp.json:");
    c.snippet(&[
        "\"env\": {",
        &format!("  \"DB_DRIVER\": \"{driver}\","),
        &format!("  \"DB_LABEL\": \"{name}\","),
        &format!("  \"DB_PERMISSIONS\": \"{perms}\","),
        &format!(
            "  \"DB_DSN_CMD\": \"/usr/bin/security find-generic-password -s db-mcp/{name} -w\""
        ),
        "}",
    ]);
}

/// An in-memory [`SecretStore`] for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use anyhow::{Result, bail};

    use super::SecretStore;
    use crate::keychain::valid_conn_name;

    /// The stored items, and every write in order.
    #[derive(Default)]
    pub(crate) struct FakeStore {
        pub(crate) items: RefCell<BTreeMap<String, String>>,
        pub(crate) writes: RefCell<Vec<(String, String)>>,
    }

    impl FakeStore {
        pub(crate) fn with(items: &[(&str, &str)]) -> Self {
            let store = Self::default();
            store.items.borrow_mut().extend(
                items
                    .iter()
                    .map(|(name, dsn)| ((*name).to_owned(), (*dsn).to_owned())),
            );
            store
        }

        pub(crate) fn items(&self) -> Vec<(String, String)> {
            self.items
                .borrow()
                .iter()
                .map(|(name, dsn)| (name.clone(), dsn.clone()))
                .collect()
        }
    }

    impl SecretStore for FakeStore {
        fn exists(&self, name: &str) -> Result<bool> {
            Ok(self.items.borrow().contains_key(name))
        }

        fn read(&self, name: &str) -> Result<Option<String>> {
            Ok(self.items.borrow().get(name).cloned())
        }

        fn write(&self, name: &str, dsn: &str) -> Result<()> {
            self.items
                .borrow_mut()
                .insert(name.to_owned(), dsn.to_owned());
            self.writes
                .borrow_mut()
                .push((name.to_owned(), dsn.to_owned()));
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<()> {
            if self.items.borrow_mut().remove(name).is_none() {
                bail!("no stored connection named \"{name}\"");
            }
            Ok(())
        }

        fn list(&self) -> Result<Vec<String>> {
            Ok(self.items.borrow().keys().cloned().collect())
        }

        fn rename(&self, from: &str, to: &str) -> Result<()> {
            if !valid_conn_name(to) {
                bail!("invalid name \"{to}\": use letters, digits, dot, dash or underscore only");
            }
            if from == to {
                bail!("the new name is the same as the old one");
            }
            if !valid_conn_name(from) {
                bail!("invalid name \"{from}\": use letters, digits, dot, dash or underscore only");
            }
            let mut items = self.items.borrow_mut();
            if items.contains_key(to) {
                bail!("\"{to}\" already exists — pick another name or delete it first");
            }
            let Some(dsn) = items.remove(from) else {
                bail!(
                    "no stored connection named \"{from}\" (list them with: db-mcp keychain list)"
                );
            };
            items.insert(to.to_owned(), dsn);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::Cursor;

    use super::fake::FakeStore;
    use super::*;
    use crate::cli::logger::SharedBuf;
    use crate::cli::probe::{ProbeResult, safe_target};
    use crate::cli::style::Style;
    use crate::config::ResolvedConfig;

    struct Run<T = ()> {
        result: Result<T>,
        stdout: String,
        stderr: String,
    }

    impl<T> Run<T> {
        fn ok(self) -> String {
            if let Err(e) = self.result {
                panic!("failed with {e:#}; stdout so far: {:?}", self.stdout);
            }
            self.stdout
        }

        fn err(self) -> (String, String) {
            match self.result {
                Ok(_) => panic!("succeeded; stdout: {:?}", self.stdout),
                Err(e) => (e.to_string(), self.stdout),
            }
        }
    }

    fn run_any<T>(
        answers: &str,
        command: impl FnOnce(&mut Prompter, &mut Console) -> Result<T>,
    ) -> Run<T> {
        let out = SharedBuf::default();
        let err = SharedBuf::default();
        let mut console = Console::new(Box::new(out.clone()), Box::new(err.clone()), Style::PLAIN);
        let mut prompter = Prompter::new(Box::new(Cursor::new(answers.as_bytes().to_vec())), false);
        let result = command(&mut prompter, &mut console);
        Run {
            result,
            stdout: out.contents(),
            stderr: err.contents(),
        }
    }

    fn run(answers: &str, command: impl FnOnce(&mut Prompter, &mut Console) -> Result<()>) -> Run {
        let run = run_any(answers, command);
        assert_eq!(run.stderr, "", "nothing goes to stderr");
        run
    }

    struct FakeProber {
        ok: bool,
        version: Option<&'static str>,
        error: Option<&'static str>,
        elapsed_ms: u128,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl FakeProber {
        fn connecting() -> Self {
            FakeProber {
                ok: true,
                version: Some("PostgreSQL 16.4"),
                error: None,
                elapsed_ms: 7,
                calls: RefCell::default(),
            }
        }

        fn refused() -> Self {
            FakeProber {
                ok: false,
                version: None,
                error: Some("connect ECONNREFUSED 127.0.0.1:1"),
                elapsed_ms: 2,
                calls: RefCell::default(),
            }
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.borrow().clone()
        }
    }

    impl Prober for FakeProber {
        fn probe(&self, cfg: &ResolvedConfig, dsn: &str) -> ProbeResult {
            self.calls
                .borrow_mut()
                .push((cfg.display_name.to_owned(), dsn.to_owned()));
            ProbeResult {
                ok: self.ok,
                driver: cfg.display_name.to_owned(),
                target: safe_target(cfg.sql_driver, dsn),
                version: self.version.map(str::to_owned),
                elapsed_ms: self.elapsed_ms,
                error: self.error.map(str::to_owned),
            }
        }
    }

    struct FailingStore;

    impl SecretStore for FailingStore {
        fn exists(&self, _: &str) -> Result<bool> {
            bail!("keychain lookup failed: User interaction is not allowed.")
        }
        fn read(&self, _: &str) -> Result<Option<String>> {
            bail!("keychain read failed: User interaction is not allowed.")
        }
        fn write(&self, _: &str, _: &str) -> Result<()> {
            bail!("keychain write failed: User interaction is not allowed.")
        }
        fn delete(&self, _: &str) -> Result<()> {
            bail!("keychain delete failed: User interaction is not allowed.")
        }
        fn list(&self) -> Result<Vec<String>> {
            bail!("keychain list failed: User interaction is not allowed.")
        }
        fn rename(&self, _: &str, _: &str) -> Result<()> {
            bail!("keychain read failed: User interaction is not allowed.")
        }
    }

    fn add(store: &FakeStore, preset: Option<&str>, answers: &str) -> Run {
        let prober = FakeProber::connecting();
        let run = run(answers, |p, c| {
            store_connection(store, &prober, p, c, preset, false)
        });
        assert_eq!(prober.calls(), [], "no connection test");
        run
    }

    fn update(store: &FakeStore, preset: Option<&str>, answers: &str) -> Run {
        let prober = FakeProber::connecting();
        let run = run(answers, |p, c| {
            store_connection(store, &prober, p, c, preset, true)
        });
        assert_eq!(prober.calls(), [], "no connection test");
        run
    }

    fn writes(store: &FakeStore) -> Vec<(String, String)> {
        store.writes.borrow().clone()
    }

    fn pair(name: &str, dsn: &str) -> (String, String) {
        (name.to_owned(), dsn.to_owned())
    }

    fn snippet(driver: &str, perms: &str, name: &str) -> String {
        format!(
            "\n  i Add this to the project's .mcp.json:\n  │ \"env\": {{\n  │   \"DB_DRIVER\": \"{driver}\",\n  │   \"DB_LABEL\": \"{name}\",\n  │   \"DB_PERMISSIONS\": \"{perms}\",\n  │   \"DB_DSN_CMD\": \"/usr/bin/security find-generic-password -s db-mcp/{name} -w\"\n  │ }}\n"
        )
    }

    // add

    #[test]
    fn add_postgres_with_tls_and_snippet_including_db_label() {
        let store = FakeStore::default();
        // name, driver, host, port(default), user, pass, db, tls(require), test(n), perms(default)
        let out = add(
            &store,
            None,
            "zzz\npostgres\nh\n\nu\np w\nd\nrequire\nn\n\n",
        )
        .ok();
        assert_eq!(
            writes(&store),
            [pair("zzz", "postgres://u:p%20w@h:5432/d?sslmode=require")]
        );
        assert!(
            out.contains("✔ Stored db-mcp/zzz in the login Keychain."),
            "{out}"
        );
        assert!(out.ends_with(&snippet("postgres", "read", "zzz")), "{out}");
    }

    #[test]
    fn add_postgres_with_default_tls_omits_sslmode() {
        let store = FakeStore::default();
        add(&store, Some("pg"), "postgres\nh\n\nu\np\nd\n\nn\n\n").ok();
        assert_eq!(writes(&store), [pair("pg", "postgres://u:p@h:5432/d")]);
    }

    #[test]
    fn add_sqlserver_with_instance_and_tls_skips_port() {
        let store = FakeStore::default();
        // driver, host, instance, user, pass, db, tls(no-verify), test(n), perms
        let out = add(
            &store,
            Some("ms"),
            "sqlserver\nsql.corp\nSQLEXPRESS\nsa\nx;y\nmy db\nno-verify\nn\nread,create\n",
        )
        .ok();
        assert!(
            !out.contains("? Port"),
            "port must be skipped for named instance: {out}"
        );
        assert_eq!(
            writes(&store),
            [pair(
                "ms",
                "sqlserver://sa:x;y@sql.corp?database=my+db&instance=SQLEXPRESS&encrypt=true&trustservercertificate=true"
            )]
        );
        assert!(
            out.ends_with(&snippet("sqlserver", "read,create", "ms")),
            "{out}"
        );
    }

    #[test]
    fn add_sqlserver_without_instance_prompts_for_port_and_require_tls() {
        let store = FakeStore::default();
        // driver, host, instance(blank), port(1434), user, pass, db, tls(require), test(n), perms
        add(
            &store,
            Some("ms"),
            "sqlserver\nsql.corp\n\n1434\nsa\npw\nsales\nrequire\nn\n\n",
        )
        .ok();
        assert_eq!(
            writes(&store),
            [pair(
                "ms",
                "sqlserver://sa:pw@sql.corp:1434?database=sales&encrypt=true"
            )]
        );
    }

    #[test]
    fn add_oracle_service_and_sid() {
        let store = FakeStore::default();
        let out = add(
            &store,
            Some("ora"),
            "Oracle\nh\n\nu\np@w\nSVC\nn\nread,update\n",
        )
        .ok();
        assert_eq!(writes(&store), [pair("ora", "oracle://u:p@w@h:1521/SVC")]);
        assert!(
            out.ends_with(&snippet("oracle", "read,update", "ora")),
            "{out}"
        );

        let store = FakeStore::default();
        add(&store, Some("sid"), "oracle\nh\n1522\nu\npw\n\nORCL\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair("sid", "oracle://u:pw@h:1522/?SID=ORCL")]
        );
    }

    #[test]
    fn add_validates_permissions_and_reprompts_on_invalid_tokens() {
        let store = FakeStore::default();
        let out = add(
            &store,
            Some("pg"),
            "postgres\nh\n\nu\np\nd\n\nn\nread,admin\ndelete, read\n",
        )
        .ok();
        assert!(
            out.contains("unknown permission \"admin\""),
            "invalid permission should be reported: {out}"
        );
        assert!(
            out.ends_with(&snippet("postgres", "read,delete", "pg")),
            "canonical permission order expected: {out}"
        );
    }

    // update: nonsecret prefill, password rotation, preserving options

    #[test]
    fn update_prefills_nonsecret_fields_preserves_password_and_custom_options() {
        let original = "sqlserver://sa:oldsecret@sql.corp?database=sales&instance=SQLEXPRESS&encrypt=true&trustservercertificate=true&appname=mytool";
        let store = FakeStore::with(&[("ms", original)]);
        // Press Enter through every prompt: driver, host, instance, user, password(blank=keep), db, tls, test(n), perms
        let out = update(&store, Some("ms"), "\n\n\n\n\n\n\nn\n\n").ok();

        assert!(out.contains("(sqlserver)"), "{out}");
        assert!(out.contains("Host (sql.corp)"), "{out}");
        assert!(out.contains("(SQLEXPRESS)"), "{out}");
        assert!(out.contains("User (sa)"), "{out}");
        assert!(
            out.contains("Password (leave blank to keep current)"),
            "{out}"
        );
        assert!(out.contains("Database (sales)"), "{out}");
        assert!(out.contains("(no-verify)"), "{out}");
        assert!(
            !out.contains("oldsecret"),
            "existing password must NEVER be printed in prompts: {out}"
        );
        assert_eq!(writes(&store), [pair("ms", original)]);
    }

    #[test]
    fn changing_hosts_never_copies_a_password_to_the_new_host() {
        let store = FakeStore::with(&[("pg", "postgres://app:oldpw@db.corp:5432/billing")]);
        let out = update(&store, Some("pg"), "\nnew.corp\n\n\n\n\n\nn\n\n").ok();
        assert!(!out.contains("keep current"));
        assert!(!writes(&store)[0].1.contains("oldpw"));
    }

    #[test]
    fn update_rotates_password_and_clears_instance_to_switch_to_port() {
        let original = "sqlserver://sa:oldsecret@sql.corp?database=sales&instance=SQLEXPRESS&encrypt=true&appname=mytool";
        let store = FakeStore::with(&[("ms", original)]);
        // driver(keep), host(keep), instance('-' to clear), port(1433 default), user(keep), new password, db(keep), tls(keep), test(n), perms
        let out = update(&store, Some("ms"), "\n\n-\n\n\nnewsecret\n\n\nn\n\n").ok();
        assert!(!out.contains("oldsecret"), "{out}");
        assert!(!out.contains("newsecret"), "{out}");
        assert_eq!(
            writes(&store),
            [pair(
                "ms",
                "sqlserver://sa:newsecret@sql.corp:1433?database=sales&encrypt=true&appname=mytool"
            )]
        );
    }

    #[test]
    fn update_postgres_preserves_extra_options_and_updates_tls_mode() {
        let original =
            "postgres://app:oldpw@db.corp:5433/billing?sslmode=verify-full&application_name=worker";
        let store = FakeStore::with(&[("pg", original)]);
        // Keep everything including TLS (verify-full preserved!)
        update(&store, Some("pg"), "\n\n\n\n\n\n\nn\n\n").ok();
        assert_eq!(writes(&store), [pair("pg", original)]);

        // Now change TLS from require -> no-verify and rotate password, keeping application_name
        let store = FakeStore::with(&[("pg", original)]);
        update(&store, Some("pg"), "\n\n\n\nrotpw\n\nno-verify\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair(
                "pg",
                "postgres://app:rotpw@db.corp:5433/billing?application_name=worker&sslmode=no-verify"
            )]
        );
    }

    #[test]
    fn update_oracle_preserves_sid_and_allows_switching_service_to_sid() {
        let original_sid = "oracle://hr:oldpw@ora:1522/?SID=ORCL&extra=1";
        let store = FakeStore::with(&[("ora", original_sid)]);
        // driver(keep), host(keep), port(keep), user(keep), password(keep), service(blank -> SID), sid(keep), test(n), perms
        update(&store, Some("ora"), "\n\n\n\n\n\n\nn\n\n").ok();
        assert_eq!(writes(&store), [pair("ora", original_sid)]);

        let original_svc = "oracle://hr:oldpw@ora:1521/ORCLPDB1";
        let store = FakeStore::with(&[("ora", original_svc)]);
        // Switch service -> SID with '-'
        update(&store, Some("ora"), "\n\n\n\n\n-\nXE\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair("ora", "oracle://hr:oldpw@ora:1521/?SID=XE")]
        );
    }

    #[test]
    fn update_refuses_missing_connection_and_handles_unparseable_existing_dsn() {
        let store = FakeStore::default();
        let (err, _) = update(&store, Some("missing"), "").err();
        assert!(
            err.contains("no stored connection named \"missing\""),
            "{err}"
        );

        // Corrupted existing entry can still be repaired via update.
        let store = FakeStore::with(&[("broken", "not-a-url")]);
        let out = update(&store, Some("broken"), "postgres\nh\n\nu\np\nd\n\nn\n\n").ok();
        assert!(out.contains("could not be parsed"), "{out}");
        assert_eq!(writes(&store), [pair("broken", "postgres://u:p@h:5432/d")]);

        // Premature EOF during update must abort without writing to the store.
        let store = FakeStore::with(&[("pg", "postgres://u:p@h:5432/d")]);
        let (err, _) = update(&store, Some("pg"), "\n\n").err();
        assert_eq!(err, "input ended before every question was answered");
        assert!(writes(&store).is_empty());
    }

    #[test]
    fn add_refuses_existing_or_invalid_name_and_eof() {
        let store = FakeStore::with(&[("zzz", "postgres://u:p@h/d")]);
        let (err, _) = add(&store, Some("zzz"), "").err();
        assert_eq!(
            err,
            "\"zzz\" already exists — use: db-mcp keychain update zzz"
        );

        let (err, _) = add(&store, None, "bad name!\n").err();
        assert_eq!(
            err,
            "invalid name: use letters, digits, dot, dash or underscore only"
        );

        let (err, _) = add(&FakeStore::default(), None, "zzz\npostgres\n").err();
        assert_eq!(err, "input ended before every question was answered");
    }

    #[test]
    fn picker_accepts_decimal_index_or_exact_name() {
        let store = FakeStore::with(&[
            ("a", "postgres://u:p@h:5432/a"),
            ("b", "postgres://u:p@h:5432/b"),
        ]);
        let out = update(&store, None, "2\n\n\n\n\n\n\n\nn\n\n").ok();
        assert!(out.contains("Updated db-mcp/b"), "{out}");

        for bad in ["0", "3", "1.5", "0x1", "A", "c"] {
            let (err, _) = update(&store, None, &format!("{bad}\n")).err();
            assert_eq!(err, "no such connection", "{bad:?}");
        }
    }

    #[test]
    fn connection_test_before_storing_controls_write() {
        let store = FakeStore::default();
        let prober = FakeProber::refused();
        let run = run_any("postgres\n127.0.0.1\n1\nu\np\nd\n\n\n\n", |p, c| {
            store_connection(&store, &prober, p, c, Some("zzz"), false)
        });
        assert!(run.stderr.contains("Could not connect"), "{}", run.stderr);
        assert!(run.ok().contains("Nothing was stored."));
        assert!(writes(&store).is_empty());

        let store = FakeStore::default();
        let prober = FakeProber::connecting();
        let run = run_any("postgres\n127.0.0.1\n1\nu\np\nd\nrequire\n\n\n", |p, c| {
            store_connection(&store, &prober, p, c, Some("zzz"), false)
        });
        assert_eq!(run.stderr, "");
        assert!(run.ok().contains("Connected to postgres 127.0.0.1:1/d"));
        assert_eq!(
            writes(&store),
            [pair("zzz", "postgres://u:p@127.0.0.1:1/d?sslmode=require")]
        );
    }

    // list, rename, delete, test

    #[test]
    fn list_rename_delete_and_test_work_on_fake_store() {
        let store = FakeStore::with(&[
            ("b", "sqlserver://sa:x@h?database=d&instance=SQLEXPRESS"),
            ("a", "postgres://u:p@h:5432/a"),
        ]);
        let out = run("", |_, c| list_stored(&store, c)).ok();
        assert_eq!(out, "  a\n  b\n");

        let out = run("", |p, c| {
            rename_stored(&store, p, c, Some("a"), Some("a2"))
        })
        .ok();
        assert!(out.contains("Renamed db-mcp/a to db-mcp/a2."), "{out}");
        assert!(out.contains("\"DB_LABEL\": \"a2\""), "{out}");

        let prober = FakeProber::connecting();
        let res = run_any("", |p, c| test_stored(&store, &prober, p, c, Some("b")));
        assert!(res.result.unwrap());
        assert!(
            res.stdout
                .contains(r"Connected to sqlserver h\SQLEXPRESS/d")
        );

        let out = run("n\n", |p, c| delete_stored(&store, p, c, Some("a2"))).ok();
        assert!(out.contains("Nothing was deleted."));
        assert!(store.exists("a2").unwrap());

        let out = run("y\n", |p, c| delete_stored(&store, p, c, Some("a2"))).ok();
        assert!(out.contains("Deleted db-mcp/a2."));
        assert_eq!(
            store.items(),
            [pair(
                "b",
                "sqlserver://sa:x@h?database=d&instance=SQLEXPRESS"
            )]
        );
    }

    // Keychain failures vs missing

    #[test]
    fn keychain_failures_are_reported_not_treated_as_missing_or_empty() {
        let prober = FakeProber::connecting();

        let (err, _) = run("", |_, c| list_stored(&FailingStore, c)).err();
        assert!(err.contains("User interaction is not allowed"), "{err}");

        let (err, _) = run("", |p, c| {
            store_connection(&FailingStore, &prober, p, c, Some("dev"), false)
        })
        .err();
        assert!(err.contains("User interaction is not allowed"), "{err}");

        let (err, _) = run("", |p, c| {
            store_connection(&FailingStore, &prober, p, c, Some("dev"), true)
        })
        .err();
        assert!(err.contains("User interaction is not allowed"), "{err}");

        let (err, _) = run("", |p, c| delete_stored(&FailingStore, p, c, Some("dev"))).err();
        assert!(err.contains("User interaction is not allowed"), "{err}");

        let (err, _) = run_any("", |p, c| {
            test_stored(&FailingStore, &prober, p, c, Some("dev"))
        })
        .err();
        assert!(err.contains("User interaction is not allowed"), "{err}");
    }
}
