//! The `keychain` commands, the port of cli/keychain.ts: add, update,
//! list, rename, test and delete stored connections. Each works on a
//! [`SecretStore`], the login Keychain when run, and connection tests go
//! through a [`Prober`], so tests can use in-memory stand-ins.

use anyhow::{Result, anyhow, bail};

use super::logger::Console;
use super::probe::{Prober, probe_config, report_probe};
use super::prompt::Prompter;
use crate::drivers::{DRIVER_CHOICES, SqlDriver, resolve_driver};
use crate::dsn::{DsnFields, build_dsn, driver_from_dsn};
use crate::js::js_string_to_number;
use crate::keychain::valid_conn_name;

/// Where connection secrets are stored, by connection name.
pub trait SecretStore {
    /// The stored DSN, or `None` when there is none.
    fn read(&self, name: &str) -> Option<String>;
    /// Stores `dsn` under `name`, replacing what was there.
    fn write(&self, name: &str, dsn: &str) -> Result<()>;
    fn delete(&self, name: &str) -> Result<()>;
    /// The stored names, sorted.
    fn list(&self) -> Vec<String>;
    fn rename(&self, from: &str, to: &str) -> Result<()>;
}

/// The macOS login Keychain.
pub struct MacKeychain;

impl SecretStore for MacKeychain {
    fn read(&self, name: &str) -> Option<String> {
        crate::keychain::read_connection(name)
    }

    fn write(&self, name: &str, dsn: &str) -> Result<()> {
        crate::keychain::write_connection(name, dsn)
    }

    fn delete(&self, name: &str) -> Result<()> {
        crate::keychain::delete_connection(name)
    }

    fn list(&self) -> Vec<String> {
        crate::keychain::list_connections()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        crate::keychain::rename_connection(from, to)
    }
}

/// `keychain add` and `keychain update`: asks for every field, offers to
/// test the connection, then stores the DSN. `preset` is the name given on
/// the command line; without one, add asks for a name and update picks a
/// stored connection.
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
    if !is_update && store.read(&name).is_some() {
        bail!("\"{name}\" already exists — use: db-mcp keychain update {name}");
    }

    let driver = p.choice(c, "Database type", &DRIVER_CHOICES)?;
    let info = resolve_driver(&driver).ok_or_else(|| anyhow!("unknown driver"))?;

    let host = p.required(c, "Host")?;
    let port = p.port(c, info.default_port)?;
    let user = p.required(c, "User")?;
    let password = p.password(c, "Password")?;

    let mut database = String::new();
    let mut oracle_sid = String::new();
    if info.sql_driver == SqlDriver::Oracle {
        let service = p.text(
            c,
            "Oracle service name (leave blank to connect by SID)",
            None,
        );
        if service.is_empty() {
            oracle_sid = p.required(c, "Oracle SID")?;
        } else {
            database = service;
        }
    } else {
        database = p.required(c, "Database")?;
    }

    let fields = DsnFields {
        host,
        port,
        user,
        password,
        database,
        oracle_sid,
    };
    let dsn = build_dsn(info.sql_driver, &fields)?;

    // Catch bad credentials here rather than the next time an agent runs a
    // query.
    if p.yes_no(c, "Test this connection before storing?", true) {
        let result = prober.probe(&probe_config(info), &dsn);
        report_probe(c, &result);
        if !result.ok && !p.yes_no(c, "Store it anyway?", false) {
            c.warn("Nothing was stored.");
            return Ok(());
        }
    }

    store.write(&name, &dsn)?;
    // Verify the readback without ever printing the secret.
    if store.read(&name).as_deref() != Some(dsn.as_str()) {
        c.warn("stored, but readback verification failed");
    }

    let perms = p.text(
        c,
        "Permissions for the .mcp.json snippet (not stored in Keychain)",
        Some("read"),
    );

    c.plain("");
    let verb = if is_update { "Updated" } else { "Stored" };
    c.success(&format!("{verb} db-mcp/{name} in the login Keychain."));
    print_snippet(c, &driver, &perms, &name);
    Ok(())
}

/// `keychain list`
pub fn list_stored(store: &dyn SecretStore, c: &mut Console) {
    let names = store.list();
    if names.is_empty() {
        c.info("no db-mcp connections stored (add one with: db-mcp keychain add)");
        return;
    }
    for name in names {
        c.plain(&format!("  {name}"));
    }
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
    c.snippet(&[&format!(
        "\"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/{new_name} -w\""
    )]);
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
    if store.read(&target).is_none() {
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

/// `keychain test [name]`: probes a stored connection, picking one when
/// none is named. `Ok(false)` means the probe failed, which exits 1.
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
    let Some(dsn) = store.read(&target) else {
        bail!("no stored connection named \"{target}\" (list them with: db-mcp keychain list)");
    };
    // The stored DSN names its own driver in the URL scheme, so there is
    // nothing to ask: postgres:// | sqlserver:// | oracle://.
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

/// A name given on the command line; an empty one counts as not given, as
/// JavaScript's `!name` did.
fn given(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.is_empty())
}

/// Lists the stored connections and returns the one the user picks, by its
/// number in the list or by name.
fn pick_connection(store: &dyn SecretStore, p: &mut Prompter, c: &mut Console) -> Result<String> {
    let names = store.list();
    if names.is_empty() {
        bail!("no db-mcp connections stored yet (add one with: db-mcp keychain add)");
    }
    c.info("Stored connections:");
    for (i, name) in names.iter().enumerate() {
        c.plain(&format!("    {}) {name}", i + 1));
    }
    let selection = p.required(c, "Select a connection (number or name)")?;
    let n = js_string_to_number(&selection);
    if n.fract() == 0.0 && n >= 1.0 && n <= names.len() as f64 {
        return Ok(names[n as usize - 1].clone());
    }
    if names.contains(&selection) {
        return Ok(selection);
    }
    bail!("no such connection")
}

/// The env block to copy into a project's .mcp.json.
fn print_snippet(c: &mut Console, driver: &str, perms: &str, name: &str) {
    c.plain("");
    c.info("Add this to the project's .mcp.json:");
    c.snippet(&[
        "\"env\": {",
        &format!("  \"DB_DRIVER\": \"{driver}\","),
        &format!("  \"DB_PERMISSIONS\": \"{perms}\","),
        &format!("  \"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/{name} -w\""),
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
        /// A store holding `items`, with no writes yet.
        pub(crate) fn with(items: &[(&str, &str)]) -> Self {
            let store = Self::default();
            store.items.borrow_mut().extend(
                items
                    .iter()
                    .map(|(name, dsn)| ((*name).to_owned(), (*dsn).to_owned())),
            );
            store
        }

        /// The stored names and DSNs.
        pub(crate) fn items(&self) -> Vec<(String, String)> {
            self.items
                .borrow()
                .iter()
                .map(|(name, dsn)| (name.clone(), dsn.clone()))
                .collect()
        }
    }

    impl SecretStore for FakeStore {
        fn read(&self, name: &str) -> Option<String> {
            self.items.borrow().get(name).cloned()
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
                bail!("no item named {name:?}");
            }
            Ok(())
        }

        fn list(&self) -> Vec<String> {
            self.items.borrow().keys().cloned().collect()
        }

        /// Checks what keychain::rename_connection checks, with its messages.
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            if !valid_conn_name(to) {
                bail!("invalid name \"{to}\": use letters, digits, dot, dash or underscore only");
            }
            if from == to {
                bail!("the new name is the same as the old one");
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

    /// What a command printed and how it ended.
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

    /// Runs a command with `answers` piped in. Errors are returned, not
    /// printed, so only a failed connection test reaches stderr.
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

    /// [`run_any`] for a command that must print nothing to stderr.
    fn run(answers: &str, command: impl FnOnce(&mut Prompter, &mut Console) -> Result<()>) -> Run {
        let run = run_any(answers, command);
        assert_eq!(run.stderr, "", "nothing goes to stderr");
        run
    }

    /// A connection test with a canned outcome that records what it was
    /// asked to probe. It reports the driver and target as
    /// probe_connection does.
    struct FakeProber {
        ok: bool,
        version: Option<&'static str>,
        error: Option<&'static str>,
        elapsed_ms: u128,
        /// (driver display name, DSN) of every probe, in order.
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

        /// Fails as the TypeScript build's probe of 127.0.0.1:1 did.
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

    /// Adds with answers that decline the connection test, so nothing is
    /// probed.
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

    const TEST_LABEL: &str = "  ? Test this connection before storing? (Y/n) ";

    fn writes(store: &FakeStore) -> Vec<(String, String)> {
        store.writes.borrow().clone()
    }

    fn pair(name: &str, dsn: &str) -> (String, String) {
        (name.to_owned(), dsn.to_owned())
    }

    const NAME_LABEL: &str = "  ? Connection name (stored as db-mcp/<name>) ";
    const PICKER_AB: &str =
        "  i Stored connections:\n    1) a\n    2) b\n  ? Select a connection (number or name) ";

    /// The .mcp.json snippet printed after storing a connection.
    fn snippet(driver: &str, perms: &str, name: &str) -> String {
        format!(
            "\n  i Add this to the project's .mcp.json:\n  │ \"env\": {{\n  │   \"DB_DRIVER\": \"{driver}\",\n  │   \"DB_PERMISSIONS\": \"{perms}\",\n  │   \"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/{name} -w\"\n  │ }}\n"
        )
    }

    // store_connection

    /// The transcript prompt.ts and keychain.ts printed for the same answers.
    #[test]
    fn add_asks_for_every_field_and_stores_the_dsn() {
        let store = FakeStore::default();
        let out = add(&store, None, "zzz\npostgres\nh\n\nu\np w\nd\nn\n\n").ok();
        assert_eq!(writes(&store), [pair("zzz", "postgres://u:p%20w@h:5432/d")]);
        assert_eq!(
            out,
            "  ? Connection name (stored as db-mcp/<name>)   ? Database type (postgres/sqlserver/oracle)   ? Host   ? Port (5432)   ? User   ? Password \n  ? Database   ? Test this connection before storing? (Y/n)   ? Permissions for the .mcp.json snippet (not stored in Keychain) (read) \n  ✔ Stored db-mcp/zzz in the login Keychain.\n\n  i Add this to the project's .mcp.json:\n  │ \"env\": {\n  │   \"DB_DRIVER\": \"postgres\",\n  │   \"DB_PERMISSIONS\": \"read\",\n  │   \"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/zzz -w\"\n  │ }\n"
        );
    }

    #[test]
    fn add_connects_to_an_oracle_service() {
        let store = FakeStore::default();
        let out = add(
            &store,
            Some("ora"),
            "Oracle\nh\n\nu\np@w\nSVC\nn\nread,update\n",
        )
        .ok();
        assert_eq!(writes(&store), [pair("ora", "oracle://u:p@w@h:1521/SVC")]);
        assert_eq!(
            out,
            format!(
                "  ? Database type (postgres/sqlserver/oracle)   ? Host   ? Port (1521)   ? User   ? Password \n  ? Oracle service name (leave blank to connect by SID)   ? Test this connection before storing? (Y/n)   ? Permissions for the .mcp.json snippet (not stored in Keychain) (read) \n  ✔ Stored db-mcp/ora in the login Keychain.\n{}",
                snippet("oracle", "read,update", "ora")
            )
        );
    }

    #[test]
    fn add_connects_to_an_oracle_sid_when_there_is_no_service() {
        let store = FakeStore::default();
        let out = add(&store, Some("ora"), "oracle\nh\n1522\nu\npw\n\nORCL\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair("ora", "oracle://u:pw@h:1522/?SID=ORCL")]
        );
        assert!(
            out.contains(
                "  ? Oracle service name (leave blank to connect by SID)   ? Oracle SID   ? Test this connection before storing? (Y/n)   ? Permissions"
            ),
            "{out}"
        );
    }

    #[test]
    fn add_builds_a_sqlserver_dsn() {
        let store = FakeStore::default();
        add(&store, Some("ms"), "sqlserver\nh\n\nsa\nx;y\nmy db\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair("ms", "sqlserver://sa:x;y@h:1433?database=my+db")]
        );
    }

    #[test]
    fn an_empty_preset_name_is_asked_for() {
        let store = FakeStore::default();
        let out = add(&store, Some(""), "zzz\npostgres\nh\n\nu\np\nd\nn\n\n").ok();
        assert!(out.starts_with(NAME_LABEL), "{out}");
        assert_eq!(writes(&store), [pair("zzz", "postgres://u:p@h:5432/d")]);
    }

    #[test]
    fn add_refuses_a_name_that_is_already_stored() {
        let store = FakeStore::with(&[("zzz", "old")]);
        let (err, out) = add(&store, Some("zzz"), "postgres\n").err();
        assert_eq!(
            err,
            "\"zzz\" already exists — use: db-mcp keychain update zzz"
        );
        assert_eq!(out, "");
        assert!(writes(&store).is_empty());
    }

    #[test]
    fn add_refuses_an_invalid_name() {
        let store = FakeStore::default();
        let (err, out) = add(&store, None, "bad name!\npostgres\n").err();
        assert_eq!(
            err,
            "invalid name: use letters, digits, dot, dash or underscore only"
        );
        assert_eq!(out, NAME_LABEL);
        let (err, out) = update(&store, Some("a/b"), "").err();
        assert_eq!(
            err,
            "invalid name: use letters, digits, dot, dash or underscore only"
        );
        assert_eq!(out, "");
        assert!(writes(&store).is_empty());
    }

    #[test]
    fn add_fails_when_input_ends_before_every_answer() {
        let store = FakeStore::default();
        let (err, out) = add(&store, None, "zzz\npostgres\n").err();
        assert_eq!(err, "input ended before every question was answered");
        assert!(out.ends_with("  ? Host "), "{out}");
        assert!(writes(&store).is_empty());
    }

    #[test]
    fn update_picks_a_stored_connection_by_number() {
        let store = FakeStore::with(&[("a", "old a"), ("b", "old b")]);
        let out = update(&store, None, "2\npostgres\nh\n\nu\np\nd\nn\nread,delete\n").ok();
        assert_eq!(writes(&store), [pair("b", "postgres://u:p@h:5432/d")]);
        assert!(
            out.starts_with(&format!("{PICKER_AB}  ? Database type")),
            "{out}"
        );
        assert!(
            out.ends_with(&format!(
                "\n  ✔ Updated db-mcp/b in the login Keychain.\n{}",
                snippet("postgres", "read,delete", "b")
            )),
            "{out}"
        );
    }

    #[test]
    fn update_picks_a_stored_connection_by_name() {
        let store = FakeStore::with(&[("a", "old a"), ("b", "old b")]);
        update(&store, None, "a\nsqlserver\nh\n\nu\np\nd\nn\n\n").ok();
        assert_eq!(
            writes(&store),
            [pair("a", "sqlserver://u:p@h:1433?database=d")]
        );
    }

    #[test]
    fn update_of_a_preset_name_skips_the_picker() {
        let store = FakeStore::with(&[("a", "old a")]);
        let out = update(&store, Some("a"), "postgres\nh\n\nu\np\nd\nn\n\n").ok();
        assert!(out.starts_with("  ? Database type"), "{out}");
        assert_eq!(writes(&store), [pair("a", "postgres://u:p@h:5432/d")]);
    }

    #[test]
    fn the_picker_reads_numbers_as_number_does() {
        for answer in ["1", "1.0", "0x1", " 1 "] {
            let store = FakeStore::with(&[("a", "old a"), ("b", "old b")]);
            update(
                &store,
                None,
                &format!("{answer}\npostgres\nh\n\nu\np\nd\nn\n\n"),
            )
            .ok();
            assert_eq!(writes(&store)[0].0, "a", "{answer:?}");
        }
    }

    #[test]
    fn the_picker_refuses_anything_else() {
        for answer in ["0", "3", "1.5", "A", "c"] {
            let store = FakeStore::with(&[("a", "old a"), ("b", "old b")]);
            let (err, out) = update(&store, None, &format!("{answer}\n")).err();
            assert_eq!(err, "no such connection", "{answer:?}");
            assert_eq!(out, PICKER_AB, "{answer:?}");
        }
    }

    #[test]
    fn the_picker_needs_a_stored_connection() {
        let (err, out) = update(&FakeStore::default(), None, "").err();
        assert_eq!(
            err,
            "no db-mcp connections stored yet (add one with: db-mcp keychain add)"
        );
        assert_eq!(out, "");
    }

    /// Stores nothing it is given, so a readback never matches.
    struct Forgetful;

    impl SecretStore for Forgetful {
        fn read(&self, _: &str) -> Option<String> {
            None
        }
        fn write(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn list(&self) -> Vec<String> {
            Vec::new()
        }
        fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_readback_that_differs_is_reported() {
        let out = run("postgres\nh\n\nu\np\nd\nn\n\n", |p, c| {
            store_connection(
                &Forgetful,
                &FakeProber::connecting(),
                p,
                c,
                Some("zzz"),
                false,
            )
        })
        .ok();
        assert!(
            out.contains(
                "  ? Password \n  ? Database   ? Test this connection before storing? (Y/n)   ! stored, but readback verification failed\n  ? Permissions"
            ),
            "{out}"
        );
        assert!(
            out.contains("  ✔ Stored db-mcp/zzz in the login Keychain.\n"),
            "{out}"
        );
    }

    // The connection test before storing

    /// The answers that reach the connection test for db-mcp/zzz at
    /// 127.0.0.1:1, as the TypeScript build was run, less the test's answer.
    const TO_THE_TEST: &str = "postgres\n127.0.0.1\n1\nu\np\nd\n";
    const UP_TO_THE_TEST: &str = "  ? Database type (postgres/sqlserver/oracle)   ? Host   ? Port (5432)   ? User   ? Password \n  ? Database   ? Test this connection before storing? (Y/n) ";
    const TESTED_DSN: &str = "postgres://u:p@127.0.0.1:1/d";
    const REFUSED: &str = "  ✘ Could not connect to postgres 127.0.0.1:1/d (2ms)\n";

    fn add_tested(prober: &FakeProber, store: &FakeStore, answers: &str) -> Run {
        run_any(answers, |p, c| {
            store_connection(store, prober, p, c, Some("zzz"), false)
        })
    }

    #[test]
    fn a_connection_that_tests_ok_is_stored() {
        for answer in ["\n", "y\n", "Yes\n"] {
            let store = FakeStore::default();
            let prober = FakeProber::connecting();
            let run = add_tested(&prober, &store, &format!("{TO_THE_TEST}{answer}\n"));
            assert_eq!(run.stderr, "", "{answer:?}");
            assert_eq!(
                run.ok(),
                format!(
                    "{UP_TO_THE_TEST}  ✔ Connected to postgres 127.0.0.1:1/d in 7ms\n  PostgreSQL 16.4\n  ? Permissions for the .mcp.json snippet (not stored in Keychain) (read) \n  ✔ Stored db-mcp/zzz in the login Keychain.\n{}",
                    snippet("postgres", "read", "zzz")
                ),
                "{answer:?}"
            );
            assert_eq!(prober.calls(), [pair("postgres", TESTED_DSN)], "{answer:?}");
            assert_eq!(writes(&store), [pair("zzz", TESTED_DSN)], "{answer:?}");
        }
    }

    /// The TypeScript build printed exactly this for the same answers.
    #[test]
    fn a_connection_that_fails_its_test_is_not_stored_unless_asked() {
        for answer in ["n\n", "\n", "x\n", ""] {
            let store = FakeStore::default();
            let prober = FakeProber::refused();
            let run = add_tested(&prober, &store, &format!("{TO_THE_TEST}\n{answer}"));
            assert_eq!(run.stderr, REFUSED, "{answer:?}");
            assert_eq!(
                run.ok(),
                format!(
                    "{UP_TO_THE_TEST}  connect ECONNREFUSED 127.0.0.1:1\n  ? Store it anyway? (y/N)   ! Nothing was stored.\n"
                ),
                "{answer:?}"
            );
            assert_eq!(prober.calls(), [pair("postgres", TESTED_DSN)], "{answer:?}");
            assert!(writes(&store).is_empty(), "{answer:?}");
        }
    }

    #[test]
    fn a_connection_that_fails_its_test_is_stored_when_asked() {
        let store = FakeStore::default();
        let prober = FakeProber::refused();
        let run = add_tested(&prober, &store, &format!("{TO_THE_TEST}\ny\nread,update\n"));
        assert_eq!(run.stderr, REFUSED);
        assert_eq!(
            run.ok(),
            format!(
                "{UP_TO_THE_TEST}  connect ECONNREFUSED 127.0.0.1:1\n  ? Store it anyway? (y/N)   ? Permissions for the .mcp.json snippet (not stored in Keychain) (read) \n  ✔ Stored db-mcp/zzz in the login Keychain.\n{}",
                snippet("postgres", "read,update", "zzz")
            )
        );
        assert_eq!(writes(&store), [pair("zzz", TESTED_DSN)]);
    }

    #[test]
    fn a_declined_test_stores_without_probing() {
        for answer in ["n\n", "NO\n", "maybe\n"] {
            let store = FakeStore::default();
            let prober = FakeProber::refused();
            let run = add_tested(&prober, &store, &format!("{TO_THE_TEST}{answer}\n"));
            assert_eq!(run.stderr, "", "{answer:?}");
            assert!(
                run.ok()
                    .starts_with(&format!("{UP_TO_THE_TEST}  ? Permissions")),
                "{answer:?}"
            );
            assert_eq!(prober.calls(), [], "{answer:?}");
            assert_eq!(writes(&store), [pair("zzz", TESTED_DSN)], "{answer:?}");
        }
    }

    #[test]
    fn an_update_is_tested_with_the_driver_chosen() {
        let store = FakeStore::with(&[("a", "old a")]);
        let prober = FakeProber::connecting();
        let run = run_any("oracle\nh\n\nu\np\n\nXE\n\n\n", |p, c| {
            store_connection(&store, &prober, p, c, Some("a"), true)
        });
        let out = run.ok();
        assert!(
            out.contains(&format!(
                "  ? Oracle SID {TEST_LABEL}  ✔ Connected to oracle h:1521/SID=XE in 7ms\n"
            )),
            "{out}"
        );
        let dsn = "oracle://u:p@h:1521/?SID=XE";
        assert_eq!(prober.calls(), [pair("oracle", dsn)]);
        assert_eq!(writes(&store), [pair("a", dsn)]);
    }

    // list_stored

    fn listed(store: &FakeStore) -> String {
        run("", |_, c| {
            list_stored(store, c);
            Ok(())
        })
        .ok()
    }

    #[test]
    fn list_prints_each_stored_name() {
        let store = FakeStore::with(&[("b", "x"), ("a", "y")]);
        assert_eq!(listed(&store), "  a\n  b\n");
    }

    #[test]
    fn list_says_when_nothing_is_stored() {
        assert_eq!(
            listed(&FakeStore::default()),
            "  i no db-mcp connections stored (add one with: db-mcp keychain add)\n"
        );
    }

    // rename_stored

    const RENAMED_TO_NEW: &str = "  ✔ Renamed db-mcp/a to db-mcp/new.\n\n  i Update the project's .mcp.json to point at the new name:\n  │ \"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/new -w\"\n";

    #[test]
    fn rename_moves_the_connection_and_shows_the_new_snippet() {
        let store = FakeStore::with(&[("a", "dsn a")]);
        let out = run("", |p, c| {
            rename_stored(&store, p, c, Some("a"), Some("new"))
        })
        .ok();
        assert_eq!(out, RENAMED_TO_NEW);
        assert_eq!(store.items(), [pair("new", "dsn a")]);
    }

    #[test]
    fn rename_asks_for_names_not_given() {
        let store = FakeStore::with(&[("a", "dsn a"), ("b", "dsn b")]);
        let out = run("1\nnew\n", |p, c| {
            rename_stored(&store, p, c, None, Some(""))
        })
        .ok();
        assert_eq!(out, format!("{PICKER_AB}  ? New name {RENAMED_TO_NEW}"));
        assert_eq!(store.items(), [pair("b", "dsn b"), pair("new", "dsn a")]);
    }

    #[test]
    fn rename_reports_the_stores_refusal() {
        let store = FakeStore::with(&[("a", "dsn a"), ("b", "dsn b")]);
        let (err, out) = run("", |p, c| rename_stored(&store, p, c, Some("a"), Some("b"))).err();
        assert_eq!(
            err,
            "\"b\" already exists — pick another name or delete it first"
        );
        assert_eq!(out, "");
        let (err, _) = run("", |p, c| rename_stored(&store, p, c, Some("a"), None)).err();
        assert_eq!(err, "input ended before every question was answered");
    }

    // delete_stored

    #[test]
    fn delete_does_nothing_unless_confirmed() {
        for answer in ["\n", "n\n", ""] {
            let store = FakeStore::with(&[("a", "dsn a")]);
            let out = run(answer, |p, c| delete_stored(&store, p, c, Some("a"))).ok();
            assert_eq!(
                out, "  ? Delete db-mcp/a? (y/N)   ! Nothing was deleted.\n",
                "{answer:?}"
            );
            assert_eq!(store.items(), [pair("a", "dsn a")], "{answer:?}");
        }
    }

    #[test]
    fn delete_removes_the_connection_once_confirmed() {
        let store = FakeStore::with(&[("a", "dsn a"), ("b", "dsn b")]);
        let out = run("y\n", |p, c| delete_stored(&store, p, c, Some("a"))).ok();
        assert_eq!(out, "  ? Delete db-mcp/a? (y/N)   ✔ Deleted db-mcp/a.\n");
        assert_eq!(store.items(), [pair("b", "dsn b")]);
    }

    #[test]
    fn delete_picks_a_connection_when_none_is_named() {
        let store = FakeStore::with(&[("a", "dsn a"), ("b", "dsn b")]);
        let out = run("b\nyes\n", |p, c| delete_stored(&store, p, c, Some(""))).ok();
        assert_eq!(
            out,
            format!("{PICKER_AB}  ? Delete db-mcp/b? (y/N)   ✔ Deleted db-mcp/b.\n")
        );
        assert_eq!(store.items(), [pair("a", "dsn a")]);
    }

    #[test]
    fn delete_refuses_a_name_that_is_not_stored() {
        let store = FakeStore::with(&[("a", "dsn a")]);
        let (err, out) = run("y\n", |p, c| delete_stored(&store, p, c, Some("zzz"))).err();
        assert_eq!(err, "no stored connection named \"zzz\"");
        assert_eq!(out, "");
        assert_eq!(store.items(), [pair("a", "dsn a")]);
    }

    // test_stored

    fn tested(
        store: &FakeStore,
        prober: &FakeProber,
        name: Option<&str>,
        answers: &str,
    ) -> Run<bool> {
        run_any(answers, |p, c| test_stored(store, prober, p, c, name))
    }

    #[test]
    fn test_refuses_a_name_that_is_not_stored() {
        let store = FakeStore::with(&[("a", "postgres://h/d")]);
        let prober = FakeProber::connecting();
        let run = tested(&store, &prober, Some("zzz"), "");
        assert_eq!(run.stderr, "");
        assert_eq!(
            run.err(),
            (
                "no stored connection named \"zzz\" (list them with: db-mcp keychain list)"
                    .to_owned(),
                String::new()
            )
        );
        assert_eq!(prober.calls(), []);
    }

    #[test]
    fn test_takes_the_driver_from_the_dsn_scheme() {
        let cases = [
            (
                "ms",
                "sqlserver://sa:x@h:1433?database=d",
                "sqlserver",
                "h:1433/d",
            ),
            ("pg", "postgresql://u:p@h/d", "postgres", "h/d"),
            (
                "ora",
                "oracle://u:p@h:1521/?SID=XE",
                "oracle",
                "h:1521/SID=XE",
            ),
        ];
        for (name, dsn, driver, target) in cases {
            let store = FakeStore::with(&[(name, dsn)]);
            let prober = FakeProber::connecting();
            let run = tested(&store, &prober, Some(name), "");
            assert_eq!(run.stderr, "", "{name}");
            assert_eq!(
                run.stdout,
                format!("  ✔ Connected to {driver} {target} in 7ms\n  PostgreSQL 16.4\n"),
                "{name}"
            );
            assert!(run.result.unwrap(), "{name}");
            assert_eq!(prober.calls(), [pair(driver, dsn)], "{name}");
        }
    }

    #[test]
    fn test_asks_for_the_database_type_of_an_unknown_scheme() {
        let dsn = "mysql://u:p@h:3306/d";
        let store = FakeStore::with(&[("x", dsn)]);
        let prober = FakeProber::connecting();
        let run = tested(&store, &prober, Some("x"), "mysql\nOracle\n");
        assert_eq!(
            run.stdout,
            "  ? Database type (postgres/sqlserver/oracle)     please enter one of: postgres, sqlserver, oracle\n  ? Database type (postgres/sqlserver/oracle)   ✔ Connected to oracle h:3306/d in 7ms\n  PostgreSQL 16.4\n"
        );
        assert!(run.result.unwrap());
        assert_eq!(prober.calls(), [pair("oracle", dsn)]);

        let (err, _) = tested(&store, &FakeProber::connecting(), Some("x"), "").err();
        assert_eq!(err, "input ended before every question was answered");
    }

    #[test]
    fn test_returns_false_when_the_probe_fails() {
        let store = FakeStore::with(&[("zzz", TESTED_DSN)]);
        let prober = FakeProber::refused();
        let run = tested(&store, &prober, Some("zzz"), "");
        assert_eq!(run.stderr, REFUSED);
        assert_eq!(run.stdout, "  connect ECONNREFUSED 127.0.0.1:1\n");
        assert!(!run.result.unwrap());
    }

    #[test]
    fn test_picks_a_connection_when_none_is_named() {
        let store = FakeStore::with(&[("a", "postgres://h/a"), ("b", "postgres://h/b")]);
        for name in [None, Some("")] {
            let prober = FakeProber::connecting();
            let run = tested(&store, &prober, name, "2\n");
            assert_eq!(
                run.stdout,
                format!("{PICKER_AB}  ✔ Connected to postgres h/b in 7ms\n  PostgreSQL 16.4\n"),
                "{name:?}"
            );
            assert_eq!(
                prober.calls(),
                [pair("postgres", "postgres://h/b")],
                "{name:?}"
            );
        }
        let (err, out) = tested(&FakeStore::default(), &FakeProber::connecting(), None, "").err();
        assert_eq!(
            err,
            "no db-mcp connections stored yet (add one with: db-mcp keychain add)"
        );
        assert_eq!(out, "");
    }
}
