<div align="center">

# db-mcp

**A single pure-Rust MCP server for PostgreSQL, SQL Server, and Oracle.**<br>
One process per database. Per-project CRUD gating. Zero external database clients.

![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange?style=flat-square&logo=rust&logoColor=white)
![Engines: PostgreSQL | SQL Server | Oracle](https://img.shields.io/badge/Engines-PostgreSQL%20%7C%20SQL%20Server%20%7C%20Oracle-336791?style=flat-square)
![Protocol: MCP](https://img.shields.io/badge/Protocol-MCP%20%28stdio%29-4A5568?style=flat-square)
![License: ISC](https://img.shields.io/badge/License-ISC-2EA44F?style=flat-square)

[Quick Start](#quick-start) ·
[MCP Tools](#mcp-tools) ·
[Security](#security-and-permissions) ·
[Configuration](#configuration) ·
[CLI & Keychain](#cli-and-keychain) ·
[Engines](#supported-databases) ·
[Development](#development)

</div>

---

## Why `db-mcp`?

- **Three engines, one binary, no native installs** — Pure-Rust drivers (`tokio-postgres`, `tiberius`, and `oracledb` in thin mode). No Oracle Instant Client, no ODBC, no runtime dependencies.
- **Strict per-project isolation** — One process serves **exactly one** database, configured entirely by the project's `.mcp.json`. There is no global registry, no `connection` argument, and no `list_connections` tool — an agent cannot enumerate or pivot to another database.
- **Read-only by default** — Per-project CRUD permissions (`read`, `create`, `update`, `delete`), single-statement enforcement, an unfiltered `UPDATE`/`DELETE` guard, and hard denial of DDL, `MERGE`, `SELECT … INTO`, and stored procedures.
- **Bounded by design** — Server-side row capping (`DB_MAX_ROWS`), 8,192-byte cell truncation, per-query timeouts (`DB_QUERY_TIMEOUT`), and lazy connection opening so an unreachable database never blocks startup.
- **No secrets on disk** — Built-in macOS Keychain CLI stores DSNs under `db-mcp/<name>` and resolves them at runtime through `DB_DSN_CMD` (or plug in any secret manager CLI on Linux/Windows).
- **JSONL audit trail** — Every agent-authored `query` and `explain` statement is logged to a `0600` JSONL file with operation, SQL text, row counts, duration, and errors.

```text
Project .mcp.json ──► db-mcp (MCP over stdio)
                          │
                          ├── DB_DSN_CMD  ──► macOS Keychain / secret CLI (resolved lazily)
                          ├── SQL Gate    ──► single stmt · CRUD perms · WHERE guard · no DDL
                          ├── Bounds      ──► server-side row cap · 8 KiB cell cap · timeout
                          ├── Audit Log   ──► append-only JSONL (query & explain)
                          │
                          └── Pure-Rust Driver ──► PostgreSQL │ SQL Server │ Oracle
```

---

## Quick Start

**Requirement:** Rust `1.89` or newer.

### 1. Install

```sh
cargo install --path .
```

This installs `db-mcp` (and the `smoke` test binary) into `~/.cargo/bin`. Make sure `~/.cargo/bin` is on the `PATH` your MCP client uses, or point `"command"` at the full binary path. After modifying the source, re-run `cargo install --path .`.

> [!TIP]
> To build without installing into `~/.cargo/bin`, run `cargo build --release` and point `.mcp.json` at `target/release/db-mcp`.

### 2. Store a connection (macOS Keychain)

```sh
db-mcp keychain add
```

The interactive wizard prompts for the database type, host, port, username, password (no echo), database name (or Oracle service/SID), and a connection name, **offers to test the connection before saving**, stores the DSN under `db-mcp/<name>`, and prints the `.mcp.json` snippet ready to paste.

On Linux or Windows, skip this step and use any secret-manager command in `DB_DSN_CMD` (such as `op read`, `pass`, or `aws secretsmanager`), or see [Configuration](#configuration).

### 3. Add to the project's `.mcp.json`

```json
{
  "mcpServers": {
    "db": {
      "command": "db-mcp",
      "env": {
        "DB_DRIVER": "postgres",
        "DB_PERMISSIONS": "read",
        "DB_DSN_CMD": "security find-generic-password -s db-mcp/my-app-dev -w"
      }
    }
  }
}
```

### 4. Verify the connection

```sh
db-mcp keychain test my-app-dev
```

Run `db-mcp` with no arguments in a terminal at any time for an on-screen cheat sheet of every command, environment variable, and DSN format.

---

## MCP Tools

All five tools target the single database configured for the process. All schema-introspection tools and `explain` require `read` permission.

| Tool | Arguments | Permission | Description |
| :--- | :--- | :--- | :--- |
| `query` | `sql` | Matches SQL op(s) | Executes one SQL statement. Reads (and writes with `RETURNING` / `OUTPUT`) return JSON rows capped at `DB_MAX_ROWS`; other writes return `rows_affected`. |
| `list_tables` | `schema?` | `read` | Lists base tables and views (with `table_type`), optionally filtered by schema or owner. |
| `describe_table` | `table`, `schema?` | `read` | Returns five sections: `columns`, `constraints` (PK/unique), `foreign_keys`, `referenced_by`, and `indexes`. Returns an error if the table is not found (`table "X" not found; try search_schema`). |
| `search_schema` | `pattern`, `type?`, `schema?` | `read` | Finds tables and/or columns by case-insensitive substring (`type`: `"table"` \| `"column"`; SQL `LIKE` wildcards `%` and `_` pass through). |
| `explain` | `sql` | `read` | Returns the execution plan for a read-only statement without executing it (`EXPLAIN`, `SET SHOWPLAN_ALL`, or `EXPLAIN PLAN FOR` + `DBMS_XPLAN`). |

### Result caps and safety

- **Server-side row capping (`DB_MAX_ROWS`, default `500`)** bounds what is *fetched*, not merely what is returned: PostgreSQL reads through a server-side portal cursor, SQL Server cancels the TDS row stream at the cap, and Oracle fetches at most `max_rows + 1` rows. Truncated results include `"truncated": true` and `"truncated_reason": "row limit"`.
- **Cell cap (8,192 bytes)** truncates oversized text and binary hex cells cleanly on a UTF-8 character boundary (`... [truncated, N bytes total]`) so a single `CLOB` or `BLOB` cannot blow up an agent's context window.

<details>
<summary><strong>Example tool responses</strong></summary>

**`query` (read):**

```json
{
  "columns": ["id", "name"],
  "rows": [
    { "id": 1, "name": "one" },
    { "id": 2, "name": "two" }
  ],
  "row_count": 2
}
```

**`query` (write):**

```json
{
  "rows": [],
  "row_count": 0,
  "rows_affected": 1
}
```

**`describe_table`:**

```json
{
  "columns": { "columns": ["column_name", "data_type", "..."], "rows": ["..."], "row_count": 2 },
  "constraints": { "columns": ["constraint_name", "constraint_type", "..."], "rows": ["..."], "row_count": 1 },
  "foreign_keys": { "columns": ["..."], "rows": [], "row_count": 0 },
  "referenced_by": { "columns": ["..."], "rows": ["..."], "row_count": 1 },
  "indexes": { "columns": ["index_name", "definition"], "rows": ["..."], "row_count": 1 }
}
```

</details>

---

## Security and Permissions

### Why one database per process

An earlier design loaded a machine-global config file listing every connection, which gave any project ambient authority to discover and query **all** of them. `db-mcp` removes that class of mistake completely: each project's `.mcp.json` defines its own single connection, and there is no cross-connection parameter or discovery tool.

If a retired `<config>/db-mcp/config.json` still exists on disk, `db-mcp` ignores it and prints a one-line warning to `stderr`.

### SQL permission gate

Every statement submitted to `query` (or `explain`) is validated before it ever reaches the database:

1. **Scrubbing** — Line comments (`--`), block comments (`/* … */`), quoted strings and identifiers (`'…'`, `"…"`, `[…]`, `` `…` ``), and PostgreSQL `$tag$…$tag$` dollar-quoted bodies are blanked out first so hidden semicolons or keywords cannot bypass classification.
2. **Single statement only** — Any semicolon other than trailing ones is rejected.
3. **Verb-level CRUD classification** — The statement (and every CTE body in a `WITH` clause) is walked structurally; every operation it performs must be in `DB_PERMISSIONS`.
4. **Unfiltered write guard** — `UPDATE` and `DELETE` without a top-level `WHERE` clause (including inside a CTE) are denied unless `DB_ALLOW_UNFILTERED_WRITES=true`. A `WHERE` inside a subquery does not satisfy the guard.

| SQL statement | Required permission | Notes |
| :--- | :--- | :--- |
| `SELECT`, `VALUES`, `TABLE` | `read` | `SELECT … INTO` is always denied. |
| `INSERT` | `create` | `INSERT … ON CONFLICT DO UPDATE` classifies as `create`. |
| `UPDATE` | `update` | Requires a top-level `WHERE` unless `DB_ALLOW_UNFILTERED_WRITES=true`. |
| `DELETE` | `delete` | Requires a top-level `WHERE` unless `DB_ALLOW_UNFILTERED_WRITES=true`. |
| `WITH` (CTEs) | Union of all CTEs + main statement | Walked structurally: `WITH d AS (DELETE … RETURNING …) SELECT …` requires both `read` and `delete`. Write verbs as column names or in `FOR UPDATE` row locks do not false-positive. |
| DDL (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`), `MERGE`, `EXEC` / `EXECUTE`, `CALL`, `GRANT`, etc. | **Always denied** | Denied both at top level and as the main statement after a CTE. |

> [!IMPORTANT]
> **Always pair `db-mcp` with a least-privilege database user.**
> The permission gate is a guardrail, not a sandbox. Enforce the real security boundary in the database itself so even an edge case cannot exceed what the project needs:
>
> ```sql
> -- PostgreSQL read-only example
> CREATE USER app_ro WITH PASSWORD '...';
> GRANT CONNECT ON DATABASE appdb TO app_ro;
> GRANT USAGE ON SCHEMA public TO app_ro;
> GRANT SELECT ON ALL TABLES IN SCHEMA public TO app_ro;
> ```

### Audit log

Every statement authored by the agent (`query` and `explain`) — reads and writes, successes and errors — is appended as one JSON line to the audit log. Fixed catalog queries (`list_tables`, `describe_table`, `search_schema`) and permission-gate denials (never executed) are not logged.

- **Default path:**
  - **macOS:** `~/Library/Application Support/db-mcp/audit.jsonl`
  - **Linux / Unix:** `$XDG_CONFIG_HOME/db-mcp/audit.jsonl` (fallback: `~/.config/db-mcp/audit.jsonl`)
  - **Windows:** `%AppData%\db-mcp\audit.jsonl`
- **File safety:** Created at startup with mode `0600` on Unix (fail-fast if unwritable) and reopened on every append so external log rotators (`mv`, `logrotate`) work without restarting the server.

```json
{"connection":"default","tool":"query","op":"read","sql":"SELECT id, name FROM widgets","rows":2,"duration_ms":4,"ts":"2026-11-24T17:33:25.946Z"}
{"connection":"default","tool":"query","op":"create","sql":"INSERT INTO widgets (id, name) VALUES (3, 'three')","rows":0,"rows_affected":1,"duration_ms":6,"ts":"2026-11-24T17:33:26.102Z"}
{"connection":"default","tool":"query","op":"read","sql":"SELECT * FROM missing","duration_ms":2,"error":"relation \"missing\" does not exist","ts":"2026-11-24T17:33:27.015Z"}
```

---

## Configuration

All settings come from the `env` block in the project's `.mcp.json` (or ambient environment variables for `db-mcp test`).

### Environment variables

| Variable | Required | Default | Description |
| :--- | :--- | :--- | :--- |
| `DB_DRIVER` | Yes | — | `postgres` (or `postgresql`), `sqlserver` (or `mssql`), or `oracle` |
| `DB_DSN_CMD` | DSN or fields | — | Shell command (`/bin/sh -c`) whose stdout is the full DSN (**recommended**) |
| `DB_DSN` | DSN or fields | — | Full DSN inline (prefer `DB_DSN_CMD` so no secret sits on disk) |
| `DB_PERMISSIONS` | No | `read` | Comma-separated list of `read`, `create`, `update`, `delete` |
| `DB_MAX_ROWS` | No | `500` | Maximum rows fetched and returned per query |
| `DB_QUERY_TIMEOUT` | No | `30s` | Per-query timeout in Go duration syntax (`500ms`, `30s`, `1m30s`) |
| `DB_ALLOW_UNFILTERED_WRITES` | No | `false` | Set `true` to allow `UPDATE`/`DELETE` without a top-level `WHERE` |
| `DB_AUDIT_PATH` | No | `<config>/db-mcp/audit.jsonl` | Custom path for the JSONL audit log |
| `DB_AUDIT_DISABLED` | No | `false` | Set `true` (or `1`) to disable auditing |

`DB_DSN` and `DB_DSN_CMD` are mutually exclusive and cannot be combined with `DB_PASSWORD` or `DB_PASSWORD_CMD`.

### DSN formats

| Engine | DSN format |
| :--- | :--- |
| PostgreSQL | `postgres://user:pass@host:5432/db` |
| SQL Server | `sqlserver://user:pass@host:1433?database=db` |
| Oracle (service name) | `oracle://user:pass@host:1521/service` |
| Oracle (SID) | `oracle://user:pass@host:1521/?SID=ORCL` |

- **PostgreSQL query options:** `ssl` and `sslmode` (`disable`, `no-verify`, or verified TLS such as `require`/`prefer`/`verify-ca`).
- **SQL Server query options:** `database`, `encrypt` (`true`/`false`, default `false`), `trustservercertificate` (`true`/`false`, default `false`), `instance` / `instancename` (SQL Browser), and `appname` / `app name`.

<details>
<summary><strong>Discrete-field mode (alternative to a DSN)</strong></summary>

Instead of `DB_DSN` or `DB_DSN_CMD`, you can supply connection parts separately and let `db-mcp` assemble the DSN. The password can still come from a secret command via `DB_PASSWORD_CMD`:

| Variable | Description |
| :--- | :--- |
| `DB_HOST` | Database hostname or IP (required) |
| `DB_PORT` | Port number (defaults: `5432` Postgres, `1433` SQL Server, `1521` Oracle) |
| `DB_USER` | Username (required) |
| `DB_PASSWORD` / `DB_PASSWORD_CMD` | Inline password or shell command yielding the password (mutually exclusive) |
| `DB_NAME` | Database name — or **service name** for Oracle |
| `DB_ORACLE_SID` | Oracle SID (mutually exclusive with `DB_NAME` for Oracle) |

```json
{
  "mcpServers": {
    "db": {
      "command": "db-mcp",
      "env": {
        "DB_DRIVER": "postgres",
        "DB_HOST": "db.internal",
        "DB_PORT": "5432",
        "DB_USER": "app_ro",
        "DB_PASSWORD_CMD": "security find-generic-password -s app-ro-pass -w",
        "DB_NAME": "appdb",
        "DB_PERMISSIONS": "read"
      }
    }
  }
}
```

</details>

---

## CLI and Keychain

### Server mode vs. CLI mode

One binary handles both roles by checking arguments and whether `stdin` is a TTY:

| Invocation | What happens |
| :--- | :--- |
| `db-mcp` launched by an MCP client (`stdin` is a pipe) | Serves MCP over stdio |
| `db-mcp` typed in a terminal (`stdin` is a TTY) | Prints the overview screen |
| `db-mcp <command>` | Runs the CLI subcommand |
| `db-mcp serve` | Serves MCP over stdio regardless of `stdin` |

### Command reference

| Command | Description |
| :--- | :--- |
| `db-mcp` / `db-mcp --help` | Overview of every command, environment variable, and DSN format |
| `db-mcp --version` | Print the `db-mcp` version |
| `db-mcp keychain add [name]` | Interactive setup: build DSN, optionally test it, store under `db-mcp/<name>`, print `.mcp.json` snippet |
| `db-mcp keychain update [name]` | Rotate credentials for an existing entry — no `.mcp.json` edits needed |
| `db-mcp keychain list` | List stored connection names |
| `db-mcp keychain rename [old] [new]` | Copy secret, **verify readback intact**, then delete the old item; prints the updated `DB_DSN_CMD` line |
| `db-mcp keychain test [name]` | Probe a stored entry (driver inferred from URL scheme) and report server version + latency |
| `db-mcp keychain delete [name]` | Remove a stored entry (asks for confirmation) |
| `db-mcp test` | Probe using the `DB_*` environment variables (handy for debugging a project's `.mcp.json`) |
| `db-mcp serve` | Force MCP stdio server mode |

Run `db-mcp <command> --help` for any command's specific usage.

### Debugging and scripting

Both `db-mcp keychain test` and `db-mcp test` exit non-zero on failure and never print credentials — only `host:port/database`:

```sh
# Test ambient DB_* variables
db-mcp test

# Or test an inline config before pasting it into .mcp.json
DB_DRIVER=postgres DB_DSN_CMD='security find-generic-password -s db-mcp/my-app-dev -w' db-mcp test
```

### Storing a DSN manually (macOS)

If you prefer not to use the interactive wizard:

```sh
security add-generic-password -U -a my-app-dev -s db-mcp/my-app-dev -w 'oracle://user:pass@host:1521/service'
```

Shelling out to `security` in `DB_DSN_CMD` reads the item without a GUI prompt because the Keychain ACL belongs to `/usr/bin/security`, not to `db-mcp`.

---

## Supported Databases

| Engine | Driver Crate | Supported | Verified Against |
| :--- | :--- | :--- | :--- |
| **PostgreSQL** | `tokio-postgres` | 9.5+ | PostgreSQL 16 (and 14) |
| **SQL Server** | `tiberius` | 2008+ (TDS 7.3+) | SQL Server 2019 (and 2022) |
| **Oracle** | `oracledb` (thin) | 12.1+ (12, 18, 19, 21, 23, 26) | Oracle 23 Free (and 18c / 21c XE) |

Catalog queries use long-stable `information_schema`, `sys.*`, and `all_*` views with no version-specific syntax.

### Data representation

| Data type | JSON representation | Notes |
| :--- | :--- | :--- |
| Large decimals & `bigint` | Exact string | Postgres `bigint`/`numeric` always render as strings. SQL Server `decimal`/`numeric` and Oracle `NUMBER` with **>15 significant digits** render as exact decimal strings so IDs past 2⁵³ never silently lose precision; smaller values stay JSON numbers. |
| Binary (`bytea`, `varbinary`, `RAW`, `BLOB`, SQL Server CLR) | `"0xDEADBEEF"` | Upper-case hex with `0x` prefix (capped at 8,192 bytes). Binary inside Postgres arrays or Oracle JSON documents uses `{"type": "Buffer", "data": [...]}`. |
| Timestamps & dates | UTC ISO-8601 | Rendered as `YYYY-MM-DDTHH:MM:SS.mmmZ`. |
| Oversized text / `CLOB` / `NCLOB` | Truncated string | Cut on a UTF-8 boundary at 8,192 bytes with `... [truncated, N bytes total]`. |
| Unmapped engine types | `<unsupported type NAME>` | Applies to unmapped Postgres types (ranges, bit strings, `tsvector`, composites, etc.) and Oracle intervals, `VECTOR`, `REF CURSOR`, and objects. Oracle `XMLTYPE` fails the query. |

### Engine-specific notes

#### PostgreSQL
- Only `ssl` and `sslmode` DSN query options are honoured. `sslrootcert`, `sslcert`, `sslkey`, `uselibpqcompat=true`, and `sslnegotiation=direct` return an explicit unsupported-option error; other query options are ignored, and `PG*` environment variables and `~/.pgpass` are not read.
- TLS certificates are verified against the OS trust store (`native-tls`).
- Timeouts are enforced server-side via `statement_timeout` (minimum `1ms`). Pool limit: 5 connections, 5-minute idle timeout, 10-second connect timeout.

#### SQL Server
- Transport encryption is **off by default** (the TDS login packet itself is still encrypted). If your server requires TLS, add `encrypt=true`; for self-signed certificates common on-prem, add `trustservercertificate=true` as well:
  ```text
  sqlserver://user:pass@host:1433?database=db&encrypt=true&trustservercertificate=true
  ```
- Non-row-returning writes run through `sp_executesql` so row counts are reported accurately (temp tables created by a write end with that statement).
- Row-cap cutoffs and query timeouts cancel the active request on the server via TDS Attention. Pool limit: 5 connections, 5-minute idle timeout, 10-second connect timeout.

#### Oracle
- Uses the pure-Rust `oracledb` thin driver — no Oracle Instant Client required.
- `explain` requires `PLAN_TABLE` to be accessible to the connected user; `list_tables` excludes materialized views.
- Pool limit: 5 connections (opened lazily), pinged before reuse to catch dropped idle connections.

> [!WARNING]
> **Oracle legacy 10G password verifiers**
> Thin drivers require an **11G or newer** password verifier. An account that carries only a legacy 10G verifier fails with `not implemented: password verifier type 0x939` regardless of how new the Oracle server is — even though SQL\*Plus still connects, making it look like a bad password.
>
> `db-mcp` converts that failure into an actionable hint. Confirm it with:
>
> ```sql
> SELECT username, password_versions FROM dba_users WHERE username = '<USER>';
> ```
>
> If `PASSWORD_VERSIONS` is `10G` alone, have a DBA reset the account's password (with `SQLNET.ALLOWED_LOGON_VERSION_SERVER` at `11` or lower) to generate an 11G/12C verifier.

---

## Limitations

- **Supported engines:** PostgreSQL, SQL Server, and Oracle only (adding MySQL or SQLite requires a new adapter under `src/db/`).
- **SQL scope:** DDL, `TRUNCATE`, `MERGE`, `SELECT … INTO`, and stored procedures are deliberately denied. `INSERT … ON CONFLICT DO UPDATE` classifies as `create` only.
- **Bound parameters:** Agents inline literals in SQL (no separate parameter array yet).
- **Oracle connectivity:** Host + port with service name or SID only (no Oracle wallets or TNS aliases); `list_tables` excludes materialized views.
- **Keychain CLI:** macOS-only (`security`); the MCP server binary itself runs on any OS where it builds.
- **Audit log:** No built-in rotation and no per-line `fsync` (reopened on each write so external rotation tools work cleanly).

---

## Development

### Unit tests and linting

The default test suite is fully hermetic — no Docker, network, or Keychain access required:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

It covers the SQL classifier and permission gate, config parsing, DSN round-trips, value decoding and cell caps, keychain parsing, error formatting, the CLI, and the MCP server over JSON-RPC.

> [!CAUTION]
> **Never run `cargo test -- --ignored` without a module filter.**
> `keychain::tests::live_round_trip` writes to and deletes from your real macOS login Keychain.

<details>
<summary><strong>Repository layout</strong></summary>

```text
src/
  main.rs             entry point — piped bare launch serves MCP, anything else runs the CLI
  lib.rs              library root and VERSION
  server.rs           MCP stdio server (rmcp)
  tools.rs            the 5 MCP tools and input validation
  permissions.rs      SQL scrubber, classifier, and permission gate  ← security-critical
  config.rs           DB_* environment → ResolvedConfig
  connection.rs       lazy connection and DB_DSN_CMD / DB_PASSWORD_CMD runner
  audit.rs            append-only JSONL auditor
  dsn.rs              DSN assembly and parsing for all three engines
  drivers.rs          driver names, aliases, and default ports
  duration.rs         Go-style duration parser for DB_QUERY_TIMEOUT
  keychain.rs         macOS `security` wrapper
  paths.rs            per-user config directory resolution
  errors.rs           user-facing error extraction
  js.rs               JavaScript string semantics (trim, whitespace, UTF-16 length)
  json.rs             deterministic pretty JSON formatting
  db/
    mod.rs            QueryResult / SectionResult model and DbAdapter trait
    rows.rs           row/byte cap collector
    normalize.rs      cell caps, hex encoding, decimal precision, UTC formatting
    pool.rs           lightweight async connection pool
    postgres.rs       PostgreSQL adapter (tokio-postgres)
    pg_values.rs      PostgreSQL value decoding
    mssql.rs          SQL Server adapter (tiberius)
    oracle.rs         Oracle adapter (oracledb thin driver)
    oracle_values.rs  Oracle value conversion and connection hints
  cli/
    mod.rs            launch mode detection and clap command tree
    help.rs           terminal overview screen
    style.rs          ANSI colour detection and styling
    logger.rs         formatted console output
    prompt.rs         interactive TTY prompts (hidden password input)
    keychain.rs       keychain add / update / list / rename / test / delete
    probe.rs          connection probing and safe target rendering
  bin/
    smoke.rs          end-to-end MCP client smoke harness
tests/
  cli.rs              CLI end-to-end integration tests
  server.rs           MCP JSON-RPC server integration tests
  fixtures/
    tools_list.json   tool schema snapshot fixture
```

</details>

<details>
<summary><strong>Live adapter tests (module-filtered)</strong></summary>

Each database adapter includes ignored live tests that run against the Docker containers in the smoke-harness section below. Always pass a module filter:

```sh
TZ=America/New_York DB_MCP_TEST_PG_DSN=postgres://postgres:smoke@127.0.0.1:55432/postgres \
  cargo test --lib db::postgres -- --ignored

DB_MCP_TEST_MSSQL_DSN='sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master' \
  cargo test --lib db::mssql -- --ignored

TZ=America/New_York DB_MCP_TEST_ORACLE_DSN=oracle://smoke:smoke@127.0.0.1:51521/FREEPDB1 \
  cargo test --lib db::oracle -- --ignored
```

</details>

<details>
<summary><strong>End-to-end smoke harness (Docker)</strong></summary>

`src/bin/smoke.rs` builds a standalone MCP client (`target/release/smoke`) that spawns the sibling `db-mcp` binary over stdio and runs twelve live checks: all five tools, an insert, a database error, and four statements the permission gate must deny (`delete`, unfiltered `delete`, `drop`, and multi-statement).

Prerequisites: a `widgets(id, name)` table and `DB_PERMISSIONS=read,create` (without `delete`). Set `DB_AUDIT_DISABLED=true` to keep smoke runs out of your audit log. Pass an explicit path (`target/release/smoke /path/to/db-mcp`) to test a different binary.

**PostgreSQL:**

```sh
docker run -d --name db-mcp-smoke-pg -p 55432:5432 -e POSTGRES_PASSWORD=smoke postgres:16
until docker exec db-mcp-smoke-pg pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1; do sleep 1; done
docker exec db-mcp-smoke-pg psql -U postgres -v ON_ERROR_STOP=1 -c "
  CREATE TABLE widgets (id int primary key, name text);
  CREATE TABLE gadgets (id int primary key, widget_id int references widgets(id), label text unique);
  CREATE INDEX gadgets_widget_idx ON gadgets (widget_id);
  INSERT INTO widgets VALUES (1, 'one'), (2, 'two');
"

cargo build --release
env DB_DRIVER=postgres DB_HOST=127.0.0.1 DB_PORT=55432 \
  DB_USER=postgres DB_PASSWORD=smoke DB_NAME=postgres \
  DB_PERMISSIONS=read,create DB_AUDIT_DISABLED=true target/release/smoke

# Reset between runs
docker exec db-mcp-smoke-pg psql -U postgres -c "DELETE FROM widgets WHERE id = 99"
```

**SQL Server** (allow 1–2 minutes to start, longer under emulation on Apple silicon):

```sh
docker run -d --name db-mcp-smoke-mssql -p 51433:1433 -e ACCEPT_EULA=Y \
  -e 'MSSQL_SA_PASSWORD=Smoke!Passw0rd' mcr.microsoft.com/mssql/server:2019-latest
sqlcmd() { docker exec db-mcp-smoke-mssql /opt/mssql-tools18/bin/sqlcmd -C -S localhost -U sa -P 'Smoke!Passw0rd' -b "$@"; }
until sqlcmd -Q "SELECT 1" >/dev/null 2>&1; do sleep 2; done
sqlcmd -Q "
  CREATE TABLE widgets (id int primary key, name nvarchar(100));
  CREATE TABLE gadgets (id int primary key, widget_id int references widgets(id), label nvarchar(100) unique);
  CREATE INDEX gadgets_widget_idx ON gadgets (widget_id);
  INSERT INTO widgets VALUES (1, N'one'), (2, N'two');
"

env DB_DRIVER=sqlserver DB_DSN='sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master' \
  DB_PERMISSIONS=read,create DB_AUDIT_DISABLED=true target/release/smoke

# Reset between runs
sqlcmd -Q "DELETE FROM widgets WHERE id = 99"
```

**Oracle** (first start takes a few minutes):

```sh
docker run -d --name db-mcp-smoke-ora -p 51521:1521 -e ORACLE_PASSWORD=smoke \
  -e APP_USER=smoke -e APP_USER_PASSWORD=smoke gvenzl/oracle-free:23-slim
until docker logs db-mcp-smoke-ora 2>&1 | grep -q 'DATABASE IS READY TO USE!'; do sleep 5; done
docker exec -i db-mcp-smoke-ora sqlplus -s smoke/smoke@//localhost/FREEPDB1 <<'SQL'
WHENEVER SQLERROR EXIT FAILURE
CREATE TABLE widgets (id NUMBER PRIMARY KEY, name VARCHAR2(100));
CREATE TABLE gadgets (id NUMBER PRIMARY KEY, widget_id NUMBER REFERENCES widgets(id), label VARCHAR2(100) UNIQUE);
CREATE INDEX gadgets_widget_idx ON gadgets (widget_id);
INSERT INTO widgets VALUES (1, 'one');
INSERT INTO widgets VALUES (2, 'two');
COMMIT;
SQL

env DB_DRIVER=oracle DB_HOST=127.0.0.1 DB_PORT=51521 DB_USER=smoke DB_PASSWORD=smoke \
  DB_NAME=FREEPDB1 DB_PERMISSIONS=read,create DB_AUDIT_DISABLED=true target/release/smoke

# Reset between runs
printf 'DELETE FROM widgets WHERE id = 99;\nCOMMIT;\n' | docker exec -i db-mcp-smoke-ora sqlplus -s smoke/smoke@//localhost/FREEPDB1
```

To test other versions, swap the image tag (any `postgres` tag, `mcr.microsoft.com/mssql/server:2022-latest`, or `gvenzl/oracle-xe:21-slim` / `18-slim` using service `XEPDB1`). Remove containers when finished:

```sh
docker rm -f db-mcp-smoke-pg db-mcp-smoke-mssql db-mcp-smoke-ora
```

</details>

<details>
<summary><strong>Upgrading from earlier builds (Go / TypeScript 0.5.0)</strong></summary>

`db-mcp` 1.0.0 is drop-in compatible with existing `.mcp.json` configurations, `DB_*` variables, macOS Keychain DSNs, tool names/schemas, and audit log paths. Notable intentional improvements over earlier builds:

- **No global `config.json`:** Move any legacy connections into per-project `.mcp.json` files and delete the old file.
- **Lossless binary values:** Binary columns (`bytea`, `varbinary`, `RAW`, `BLOB`, SQL Server CLR) return upper-case `0x…` hex instead of lossy UTF-8 text. Oracle `NCLOB` and `BLOB` now decode cleanly instead of failing the query.
- **Exact large decimals:** SQL Server `decimal`/`numeric` and Oracle `NUMBER` values with more than 15 significant digits return exact decimal strings instead of rounded IEEE-754 doubles (matching Postgres `bigint`/`numeric`).
- **UTC timestamps:** All timestamps render in UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`) rather than local offsets.
- **Clear missing-table errors:** `describe_table` on a nonexistent table now returns an error (`table "X" not found; try search_schema`) instead of five empty sections.
- **Driver-native errors & TLS:** Errors keep the underlying Rust driver's wording; Postgres honours only `ssl`/`sslmode` DSN options and verifies against the OS trust store; Oracle connection hints (10G verifier, `ORA-28040`) now fire on first connection open.

</details>

---

## License

ISC
