//! Connection secrets in the macOS login Keychain. One item per connection:
//! service `db-mcp/<name>`, account `<name>`, and the full DSN as the secret,
//! which `DB_DSN_CMD` reads back at runtime.
//!
//! Only the DSN lives here; driver, label and permissions stay in the
//! project's `.mcp.json`, so the Keychain holds the secret and nothing else.
//!
//! Listing and existence checks use macOS's native Security framework
//! (`security-framework`) directly with structured `OSStatus` errors and no
//! secret-data prompts. Writes go through `/usr/bin/security -i` over stdin
//! (hex-encoded, never in argv), and reads and deletes go through
//! `/usr/bin/security` so items stay under `/usr/bin/security`'s Keychain ACL
//! and `DB_DSN_CMD` continues to work without GUI prompts.

#[cfg(any(target_os = "macos", test))]
use std::collections::BTreeSet;
use std::fmt::Write as _;
#[cfg(target_os = "macos")]
use std::io::{Read as _, Write as _};
#[cfg(any(target_os = "macos", test))]
use std::process::ExitStatus;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

use anyhow::{Result, anyhow, bail};
#[cfg(target_os = "macos")]
use security_framework::item::{ItemClass, ItemSearchOptions, Limit};

const SERVICE_PREFIX: &str = "db-mcp";
#[cfg(any(target_os = "macos", test))]
const SERVICE_PREFIX_SLASH: &str = "db-mcp/";

/// Maximum connection name length (also fits `DB_LABEL`'s 128-byte limit).
const MAX_CONN_NAME_LEN: usize = 128;

/// Cap on the secret read back from Keychain.
#[cfg(any(target_os = "macos", test))]
const READ_MAX_BYTES: usize = 1024 * 1024;

/// Cap on stderr read from `/usr/bin/security`.
#[cfg(target_os = "macos")]
const STDERR_MAX_BYTES: usize = 64 * 1024;

/// `/usr/bin/security -i` reads lines with a 4096-byte buffer; refuse anything
/// that would come close so a secret can never be split into a second command.
const INTERACTIVE_MAX_LINE_BYTES: usize = 4094;

#[cfg(target_os = "macos")]
const SECURITY_BIN: &str = "/usr/bin/security";

/// `errSecItemNotFound` from macOS Security.framework.
#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// Exit status `/usr/bin/security` uses for `errSecItemNotFound` (`-25300 & 0xff`).
#[cfg(any(target_os = "macos", test))]
const SECURITY_EXIT_NOT_FOUND: i32 = 44;

/// Connection names are embedded in the service string and `DB_LABEL`, so keep
/// them boring: 1..=128 ASCII letters, digits, dots, dashes or underscores.
pub fn valid_conn_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CONN_NAME_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn invalid_name(name: &str) -> anyhow::Error {
    anyhow!("invalid name \"{name}\": use letters, digits, dot, dash or underscore only")
}

fn service(name: &str) -> Result<String> {
    if !valid_conn_name(name) {
        return Err(invalid_name(name));
    }
    Ok(format!("{SERVICE_PREFIX}/{name}"))
}

/// Checks whether a stored connection exists by metadata only (never reads
/// secret data and never triggers an ACL prompt). Distinguishes missing
/// (`Ok(false)`) from Keychain failures (`Err`).
pub fn connection_exists(name: &str) -> Result<bool> {
    let service = service(name)?;
    #[cfg(target_os = "macos")]
    {
        match ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(&service)
            .load_attributes(true)
            .limit(1)
            .search()
        {
            Ok(items) => Ok(!items.is_empty()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
            Err(err) => bail!("keychain lookup failed: {err}"),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = service;
        bail!("macOS Keychain is only supported on macOS")
    }
}

/// Reads the stored DSN, returning `Ok(None)` when no such item exists and
/// `Err` on invalid names or Keychain failures.
pub fn read_connection(name: &str) -> Result<Option<String>> {
    let service = service(name)?;
    #[cfg(target_os = "macos")]
    {
        // Fast metadata check via Security.framework gives an exact OSStatus
        // for missing items without spawning `/usr/bin/security`.
        if !connection_exists(name)? {
            return Ok(None);
        }

        let mut child = Command::new(SECURITY_BIN)
            .args(["find-generic-password", "-s", &service, "-w"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("keychain read failed: could not start security ({e})"))?;

        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let (out, err) = std::thread::scope(|s| {
            let err_handle = s.spawn(move || {
                let mut buf = Vec::new();
                let _ = (&mut stderr)
                    .take(STDERR_MAX_BYTES as u64)
                    .read_to_end(&mut buf);
                buf
            });
            let mut out = Vec::new();
            let read_res = (&mut stdout)
                .take(READ_MAX_BYTES as u64 + 1)
                .read_to_end(&mut out);
            drop(stdout);
            let err = err_handle.join().unwrap_or_default();
            (read_res.map(|_| out), err)
        });

        let out = out.map_err(|e| anyhow!("keychain read failed: could not read output ({e})"))?;
        let status = child
            .wait()
            .map_err(|e| anyhow!("keychain read failed: could not wait for security ({e})"))?;
        parse_read_result(status, &out, &err)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = service;
        bail!("macOS Keychain is only supported on macOS")
    }
}

/// Writes (or updates, via `-U`) the DSN under `db-mcp/<name>`.
///
/// The secret is sent over stdin to `/usr/bin/security -i` (hex-encoded with
/// `-X`), so it never appears in process argv, never prompts on `/dev/tty`,
/// and keeps `/usr/bin/security` on the item's ACL for `DB_DSN_CMD`.
pub fn write_connection(name: &str, dsn: &str) -> Result<()> {
    let service = service(name)?;
    let cmd_line = build_add_command(&service, name, dsn)?;
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new(SECURITY_BIN)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("keychain write failed: could not start security ({e})"))?;

        if let Some(mut stdin) = child.stdin.take() {
            // Ignore BrokenPipe here so we still reap the child and report its
            // actual stderr/status rather than a generic pipe error.
            if let Err(e) = stdin.write_all(cmd_line.as_bytes())
                && e.kind() != std::io::ErrorKind::BrokenPipe
            {
                let _ = child.kill();
                let _ = child.wait();
                bail!("keychain write failed: could not send command ({e})");
            }
        }

        let mut stderr = child.stderr.take().expect("stderr is piped");
        let mut err_buf = Vec::new();
        let _ = (&mut stderr)
            .take(STDERR_MAX_BYTES as u64)
            .read_to_end(&mut err_buf);
        drop(stderr);
        let status = child
            .wait()
            .map_err(|e| anyhow!("keychain write failed: could not wait for security ({e})"))?;
        check_interactive_result(status, &err_buf)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cmd_line;
        bail!("macOS Keychain is only supported on macOS")
    }
}

/// Removes a stored connection via `/usr/bin/security delete-generic-password`.
///
/// Deletion goes through `/usr/bin/security` rather than `SecItemDelete`
/// directly: items created by `/usr/bin/security` are owned by it, so an
/// unsigned `db-mcp` binary calling `SecItemDelete` fails with
/// `errSecInvalidOwnerEdit`.
pub fn delete_connection(name: &str) -> Result<()> {
    let service = service(name)?;
    #[cfg(target_os = "macos")]
    {
        if !connection_exists(name)? {
            bail!("no stored connection named \"{name}\"");
        }

        let mut child = Command::new(SECURITY_BIN)
            .args(["delete-generic-password", "-s", &service])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("keychain delete failed: could not start security ({e})"))?;

        let mut stderr = child.stderr.take().expect("stderr is piped");
        let mut err_buf = Vec::new();
        let _ = (&mut stderr)
            .take(STDERR_MAX_BYTES as u64)
            .read_to_end(&mut err_buf);
        drop(stderr);
        let status = child
            .wait()
            .map_err(|e| anyhow!("keychain delete failed: could not wait for security ({e})"))?;
        parse_delete_result(name, status, &err_buf)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = service;
        bail!("macOS Keychain is only supported on macOS")
    }
}

/// Enumerates stored `db-mcp/*` connection names, sorted. Reads only item
/// attributes via Security.framework, so it never triggers an ACL prompt, and
/// distinguishes an empty Keychain from Keychain failures.
pub fn list_connections() -> Result<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        let results = match ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .load_attributes(true)
            .limit(Limit::All)
            .search()
        {
            Ok(items) => items,
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => return Ok(Vec::new()),
            Err(err) => bail!("keychain list failed: {err}"),
        };
        let services = results
            .iter()
            .filter_map(|item| item.simplify_dict().and_then(|mut map| map.remove("svce")));
        Ok(extract_conn_names(services))
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("macOS Keychain is only supported on macOS")
    }
}

/// Moves a stored connection to a new name: copies the secret across,
/// verifies the readback matches, and only then removes the original.
pub fn rename_connection(from: &str, to: &str) -> Result<()> {
    if !valid_conn_name(to) {
        return Err(invalid_name(to));
    }
    if from == to {
        bail!("the new name is the same as the old one");
    }
    if !valid_conn_name(from) {
        return Err(invalid_name(from));
    }

    let Some(dsn) = read_connection(from)? else {
        bail!("no stored connection named \"{from}\" (list them with: db-mcp keychain list)");
    };
    if connection_exists(to)? {
        bail!("\"{to}\" already exists — pick another name or delete it first");
    }

    write_connection(to, &dsn)?;
    // Only drop the original once the copy reads back intact.
    if read_connection(to)?.as_deref() != Some(dsn.as_str()) {
        bail!("copy to \"{to}\" could not be verified; the original was left in place");
    }
    delete_connection(from)
}

/// Filters `db-mcp/<name>` service attributes to valid connection names,
/// deduplicated and sorted.
#[cfg(any(target_os = "macos", test))]
fn extract_conn_names(services: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names = BTreeSet::new();
    for svce in services {
        if let Some(name) = svce.strip_prefix(SERVICE_PREFIX_SLASH)
            && valid_conn_name(name)
        {
            names.insert(name.to_owned());
        }
    }
    names.into_iter().collect()
}

/// Encodes `bytes` as lowercase hex for `security add-generic-password -X`.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Formats one `security -i` stdin command line to store `dsn` without
/// exposing it in argv or risking line splitting inside `security -i`.
fn build_add_command(service: &str, name: &str, dsn: &str) -> Result<String> {
    let line = if dsn.is_empty() {
        format!("add-generic-password -U -s {service} -a {name} -w \"\"\n")
    } else {
        format!(
            "add-generic-password -U -s {service} -a {name} -X {}\n",
            hex_encode(dsn.as_bytes())
        )
    };
    if line.len() > INTERACTIVE_MAX_LINE_BYTES {
        bail!("connection string is too long to store in the macOS Keychain");
    }
    Ok(line)
}

/// Parses `add-generic-password: returned <code>` from `security -i` stderr.
#[cfg(any(target_os = "macos", test))]
fn parse_returned_code(stderr: &str) -> Option<i32> {
    for line in stderr.lines().rev() {
        if let Some((_, tail)) = line.rsplit_once(": returned ")
            && let Ok(code) = tail.trim().parse::<i32>()
        {
            return Some(code);
        }
    }
    None
}

/// Formats a macOS `OSStatus` code safely (static system text, never secrets).
#[cfg(any(target_os = "macos", test))]
fn format_os_status(code: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if code < 0 {
            return security_framework::base::Error::from_code(code).message();
        }
    }
    let _ = code;
    None
}

/// Evaluates the outcome of `/usr/bin/security -i`. Checks both the exit
/// status AND stderr `returned <code>` lines so OSStatus values divisible by
/// 256 (which truncate to exit code 0) are still caught as failures.
#[cfg(any(target_os = "macos", test))]
fn check_interactive_result(status: ExitStatus, stderr: &[u8]) -> Result<()> {
    let stderr_text = String::from_utf8_lossy(stderr);
    let returned_code = parse_returned_code(&stderr_text);
    let has_security_err = stderr_text
        .lines()
        .any(|line| line.trim_start().starts_with("security:"));

    if status.success() && !has_security_err && returned_code.is_none_or(|c| c == 0) {
        return Ok(());
    }

    if let Some(code) = returned_code.filter(|&c| c != 0) {
        if let Some(msg) = format_os_status(code) {
            bail!("keychain write failed: {msg} ({code})");
        }
        bail!("keychain write failed (code {code})");
    }

    // Even a partial diagnostic may include the secret or its hex encoding.
    bail!("keychain write failed ({status})")
}

/// Evaluates the outcome of `/usr/bin/security find-generic-password -w`.
/// Distinguishes missing (`Ok(None)`) from Keychain failures (`Err`).
#[cfg(any(target_os = "macos", test))]
fn parse_read_result(status: ExitStatus, stdout: &[u8], stderr: &[u8]) -> Result<Option<String>> {
    if status.success() {
        if stdout.len() > READ_MAX_BYTES {
            bail!("keychain read failed: stored connection exceeds 1 MiB");
        }
        let secret = String::from_utf8(stdout.to_vec())
            .map_err(|_| anyhow!("keychain read failed: stored connection is not valid UTF-8"))?;
        return Ok(Some(secret.trim_end_matches(['\r', '\n']).to_owned()));
    }

    let stderr_text = String::from_utf8_lossy(stderr);
    if status.code() == Some(SECURITY_EXIT_NOT_FOUND)
        && stderr_text
            .to_ascii_lowercase()
            .contains("could not be found")
    {
        return Ok(None);
    }

    if let Some(line) = stderr_text
        .lines()
        .map(str::trim)
        .rfind(|l| l.starts_with("security:"))
    {
        let clean = line.strip_prefix("security:").unwrap_or(line).trim();
        if !clean.is_empty() {
            bail!("keychain read failed: {clean}");
        }
    }
    bail!("keychain read failed ({status})")
}

/// Evaluates the outcome of `/usr/bin/security delete-generic-password`.
/// Distinguishes missing items from locked-keychain or permission errors, and
/// also checks stderr for `security:` failures in case an OSStatus truncates
/// to exit code 0.
#[cfg(any(target_os = "macos", test))]
fn parse_delete_result(name: &str, status: ExitStatus, stderr: &[u8]) -> Result<()> {
    let stderr_text = String::from_utf8_lossy(stderr);
    let security_line = stderr_text
        .lines()
        .map(str::trim)
        .rfind(|l| l.starts_with("security:"));

    if status.success() && security_line.is_none() {
        return Ok(());
    }

    if status.code() == Some(SECURITY_EXIT_NOT_FOUND)
        && stderr_text
            .to_ascii_lowercase()
            .contains("could not be found")
    {
        bail!("no stored connection named \"{name}\"");
    }

    if let Some(line) = security_line {
        let clean = line.strip_prefix("security:").unwrap_or(line).trim();
        if !clean.is_empty() {
            bail!("keychain delete failed: {clean}");
        }
    }
    bail!("keychain delete failed ({status})")
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;

    fn exit_status(code: i32) -> ExitStatus {
        // On Unix, wait status encodes exit code in bits 8..15.
        ExitStatus::from_raw(code << 8)
    }

    // valid_conn_name

    #[test]
    fn valid_conn_name_accepts_expected_names() {
        for s in ["navy-dev", "ah_product", "db.one", "A1"] {
            assert!(valid_conn_name(s), "{s:?}");
        }
        assert!(valid_conn_name(&"a".repeat(MAX_CONN_NAME_LEN)));
    }

    #[test]
    fn valid_conn_name_rejects_invalid_or_oversized_names() {
        for s in ["", "has space", "with/slash", "a;b", "quote\"", "a\nb"] {
            assert!(!valid_conn_name(s), "{s:?}");
        }
        assert!(!valid_conn_name(&"a".repeat(MAX_CONN_NAME_LEN + 1)));
    }

    // extract_conn_names

    #[test]
    fn extract_conn_names_sorts_dedupes_and_filters() {
        let services = [
            "db-mcp/navy-dev",
            "db-mcp/ah-product",
            "some-other-service",
            "db-mcp/navy-dev",
            "db-mcp/has space",
            "db-mcp/a/b",
            "db-mcp/",
            "db-mcp/A.b_c-9",
        ]
        .into_iter()
        .map(str::to_owned);
        assert_eq!(
            extract_conn_names(services),
            ["A.b_c-9", "ah-product", "navy-dev"]
        );
    }

    // build_add_command

    #[test]
    fn build_add_command_hex_encodes_secret_and_caps_line_length() {
        let cmd = build_add_command("db-mcp/dev", "dev", "postgres://u:p\" 'w\n@h:5432/d").unwrap();
        assert!(cmd.starts_with("add-generic-password -U -s db-mcp/dev -a dev -X "));
        assert!(cmd.ends_with('\n'));
        assert!(
            !cmd.contains("postgres://"),
            "plaintext DSN must not appear"
        );

        let empty = build_add_command("db-mcp/dev", "dev", "").unwrap();
        assert_eq!(
            empty,
            "add-generic-password -U -s db-mcp/dev -a dev -w \"\"\n"
        );

        let huge = "x".repeat(INTERACTIVE_MAX_LINE_BYTES);
        let err = build_add_command("db-mcp/dev", "dev", &huge).unwrap_err();
        assert!(err.to_string().contains("too long"), "{err}");
    }

    // check_interactive_result

    #[test]
    fn interactive_result_accepts_clean_zero_exit() {
        check_interactive_result(exit_status(0), b"").unwrap();
    }

    #[test]
    fn interactive_result_catches_nonzero_returned_code_even_on_zero_exit() {
        // An OSStatus divisible by 256 (like -25344) truncates to exit code 0!
        let err =
            check_interactive_result(exit_status(0), b"add-generic-password: returned -25344\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("keychain write failed"), "{err}");
        assert!(err.contains("-25344"), "{err}");
        assert!(!err.contains("supersecret"), "{err}");
    }

    #[test]
    fn interactive_result_reports_locked_keychain_and_never_leaks_secrets() {
        let dsn = "postgres://u:hunter2secret@h:5432/d";
        let hex = hex_encode(dsn.as_bytes());

        let err = check_interactive_result(
            exit_status(36),
            b"security: SecKeychainItemCreateFromContent: User interaction is not allowed.\nadd-generic-password: returned -25308\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("-25308"), "{err}");
        assert!(!err.contains("hunter2secret"), "{err}");

        // Even if stderr somehow echoed the secret or its hex, it must not leak.
        let leaky_plain = format!("security: failed near {dsn}\n");
        let err = check_interactive_result(exit_status(1), leaky_plain.as_bytes())
            .unwrap_err()
            .to_string();
        assert!(!err.contains("hunter2secret"), "{err}");

        let leaky_hex = format!("security: unknown command \"{hex}\"\n");
        let err = check_interactive_result(exit_status(1), leaky_hex.as_bytes())
            .unwrap_err()
            .to_string();
        assert!(!err.contains(&hex), "{err}");
    }

    // parse_read_result

    #[test]
    fn parse_read_result_distinguishes_found_missing_and_failures() {
        assert_eq!(
            parse_read_result(exit_status(0), b"postgres://u:p@h/d\r\n", b"").unwrap(),
            Some("postgres://u:p@h/d".to_owned())
        );

        assert_eq!(
            parse_read_result(
                exit_status(44),
                b"",
                b"security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.\n"
            )
            .unwrap(),
            None
        );

        // Exit 44 without "could not be found" is treated as a failure, not missing.
        assert!(parse_read_result(exit_status(44), b"", b"security: unexpected\n").is_err());

        // Locked keychain / interaction denied is an error, never None.
        let err = parse_read_result(
            exit_status(36),
            b"",
            b"security: SecKeychainSearchCopyNext: User interaction is not allowed.\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("User interaction is not allowed"), "{err}");

        // Oversized or non-UTF8 payloads fail cleanly without echoing bytes.
        let big = vec![b'a'; READ_MAX_BYTES + 1];
        let err = parse_read_result(exit_status(0), &big, b"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds 1 MiB"), "{err}");

        let err = parse_read_result(exit_status(0), b"hunter2\xff", b"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("UTF-8"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn parse_delete_result_distinguishes_ok_missing_and_keychain_errors() {
        parse_delete_result("dev", exit_status(0), b"").unwrap();

        let missing = parse_delete_result(
            "dev",
            exit_status(SECURITY_EXIT_NOT_FOUND),
            b"security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.\n",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(missing, "no stored connection named \"dev\"");

        let locked = parse_delete_result(
            "dev",
            exit_status(36),
            b"security: SecKeychainItemDelete: User interaction is not allowed.\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            locked.contains("User interaction is not allowed"),
            "{locked}"
        );

        let truncated = parse_delete_result(
            "dev",
            exit_status(0),
            b"security: SecKeychainItemDelete: Invalid attempt to change the owner of this item.\n",
        )
        .unwrap_err()
        .to_string();
        assert!(truncated.contains("Invalid attempt"), "{truncated}");
    }

    // Invalid names stop before touching the Keychain.

    #[test]
    fn invalid_names_fail_before_touching_the_keychain() {
        for err in [
            connection_exists("has space").unwrap_err(),
            read_connection("has space").unwrap_err(),
            write_connection("has space", "dsn").unwrap_err(),
            delete_connection("a;b").unwrap_err(),
        ] {
            assert!(err.to_string().contains("invalid name"), "{err}");
        }
    }

    #[test]
    fn rename_checks_names_before_touching_the_keychain() {
        let message = |from: &str, to: &str| rename_connection(from, to).unwrap_err().to_string();
        assert_eq!(
            message("a", "with/slash"),
            "invalid name \"with/slash\": use letters, digits, dot, dash or underscore only"
        );
        assert_eq!(
            message("same", "same"),
            "the new name is the same as the old one"
        );
        assert_eq!(
            message("has space", "ok"),
            "invalid name \"has space\": use letters, digits, dot, dash or underscore only"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires the disposable macOS CI keychain"]
    fn live_round_trip() {
        // Refuse to write to an ordinary login keychain, even with --ignored.
        let expected = std::path::PathBuf::from(
            std::env::var_os("DB_MCP_TEST_KEYCHAIN").expect("set up a disposable keychain first"),
        );
        assert!(expected.ends_with("db-mcp-test.keychain-db"));
        let current = Command::new(SECURITY_BIN)
            .args(["default-keychain", "-d", "user"])
            .output()
            .unwrap();
        assert!(current.status.success());
        let path = std::str::from_utf8(&current.stdout)
            .unwrap()
            .trim()
            .trim_matches('"');
        assert_eq!(
            std::fs::canonicalize(path).unwrap(),
            expected.canonicalize().unwrap()
        );

        let name = format!("zz-rust-selftest-{}", uuid::Uuid::new_v4());
        let renamed = format!("{name}-renamed");
        let dsn = "postgres://u:p%40ss w@h:5432/db?sslmode=disable";

        assert!(!connection_exists(&name).unwrap());
        assert_eq!(read_connection(&name).unwrap(), None);
        write_connection(&name, "first").unwrap();
        write_connection(&name, dsn).unwrap(); // -U updates in place
        assert!(connection_exists(&name).unwrap());
        assert_eq!(read_connection(&name).unwrap().as_deref(), Some(dsn));
        assert!(list_connections().unwrap().contains(&name));

        rename_connection(&name, &renamed).unwrap();
        assert_eq!(read_connection(&name).unwrap(), None);
        assert_eq!(read_connection(&renamed).unwrap().as_deref(), Some(dsn));

        delete_connection(&renamed).unwrap();
        assert_eq!(read_connection(&renamed).unwrap(), None);
        let listed = list_connections().unwrap();
        assert!(!listed.contains(&name) && !listed.contains(&renamed));

        // Deleting a missing item reports missing cleanly.
        let err = delete_connection(&renamed).unwrap_err().to_string();
        assert!(err.contains("no stored connection"), "{err}");
    }
}
