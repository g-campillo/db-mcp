# db-mcp

A single MCP server that runs SQL against **PostgreSQL, SQL Server, or Oracle**,
where the CRUD operations the agent may perform are controlled per project.

- One command, three databases (pure-Rust drivers: tokio-postgres, tiberius and
  the oracledb crate, a thin driver — **no Oracle Instant Client, no ODBC**).
- **One process serves exactly one database**, defined entirely by the project's
  own `.mcp.json`. There is no way for the agent to reach any other database.
- Permissions (`read` / `create` / `update` / `delete`, **read-only by default**),
  a row cap and a query timeout are configured per project.
- The connection opens lazily on first use — a database being down never blocks startup.
- Every agent-authored statement is **audit-logged** to JSONL.

## Why one database per process

An earlier version loaded a machine-global config file listing every connection,
so any project that ran the binary could enumerate and query **all** of them —
the project's `.mcp.json` scoped nothing. That ambient authority is gone: each
`.mcp.json` defines its own single connection, there is no `connection`
parameter and no `list_connections` tool, so an agent is confined to the one
database its project granted it. Store the secret in the macOS Keychain, not on
disk.

## Supported database versions

| Engine | Supported | Verified against |
|--------|-----------|------------------|
| PostgreSQL | 9.5+ | 16 |
| SQL Server | 2008+ (TDS 7.3) | 2019 |
| Oracle | 12.1+ | 23 Free |

The SQL Server and Oracle floors come from the drivers themselves: tiberius
speaks TDS 7.3 and later and lists SQL Server 2008 onward as supported (its CI
tests 2017, 2019 and 2022), and the oracledb crate connects to Oracle Database
12, 18, 19, 21 and 26. tokio-postgres names no minimum server version. Every
version in the "verified" column ran the full smoke suite with this build — all
five tools plus every permission denial. The TypeScript build (0.5.0) was also
verified on PostgreSQL 14, SQL Server 2022 and Oracle 18c XE and 21c XE, with
the same catalog SQL this build runs.

Nothing in the catalog queries is version-specific: they use
`information_schema` / `sys.*` / `all_*` views that have been stable for well
over a decade.

### The one real version trap (Oracle)

It is not the server version — it is the **account's password verifier**. The
oracledb crate is a thin driver, and thin drivers require an 11G or newer
verifier. An account carrying only the legacy 10G verifier fails with
`not implemented: password verifier type 0x939` no matter how new the database
is, which is easy to hit on a long-lived Oracle 19 estate. SQL*Plus still works
on such an account, so it looks like db-mcp has the password wrong.

db-mcp turns that error into an explanation, including the query to confirm it:

```sql
SELECT username, password_versions FROM dba_users WHERE username = '<USER>';
```

If the answer is `10G` alone, a DBA resetting the account's password (with
`SQLNET.ALLOWED_LOGON_VERSION_SERVER` at 11 or lower) regenerates a usable
verifier.

### SQL Server encryption

Encryption is off by default, matching the Go driver. If your server requires
it, add `encrypt=true` to the DSN — and for the self-signed certificate most
on-prem instances use, `trustservercertificate=true` as well:

```
sqlserver://user:pass@host:1433?database=db&encrypt=true&trustservercertificate=true
```

Without the second flag, the TLS layer (macOS's own, through native-tls)
rejects the self-signed certificate. That is correct behaviour, and the error
says so.

## Install

Requires Rust 1.89 or newer.

```sh
cargo build --release     # target/release/db-mcp (and the smoke harness, target/release/smoke)
```

To put `db-mcp` on your PATH, so `.mcp.json` can just say `"command": "db-mcp"`:

```sh
cargo install --path .    # copies db-mcp (and smoke) into ~/.cargo/bin
```

`~/.cargo/bin` must be on the PATH your MCP client starts servers with, or
`"command": "db-mcp"` will not be found. `cargo install` copies the binary
rather than linking the checkout, so after changing code re-run
`cargo install --path .`.

Then run `db-mcp` with no arguments to see every command, environment variable
and DSN format on one screen.

## Configure

Everything comes from the `env` block of the project's local `.mcp.json`. The
recommended setup keeps **no secret on disk**: the whole connection string lives
in the macOS Keychain and `DB_DSN_CMD` pulls it out.

```jsonc
{
  "mcpServers": {
    "db": {
      "command": "db-mcp",                     // on PATH after cargo install
      "env": {
        "DB_DRIVER": "oracle",                 // postgres | sqlserver | oracle
        "DB_PERMISSIONS": "read,create,update,delete",
        "DB_DSN_CMD": "security find-generic-password -s db-mcp/navy-dev -w"
      }
    }
  }
}
```

## Managing credentials

The built-in CLI stores connection strings in the macOS Keychain.

```sh
db-mcp                              # the overview: every command, env var and DSN format
db-mcp keychain add                 # prompts, offers to test, stores db-mcp/<name>
db-mcp keychain update              # pick an existing connection, re-enter creds
db-mcp keychain list                # list stored connection names
db-mcp keychain rename old new      # fix a name you typed wrong
db-mcp keychain test <name>         # connect using a stored connection
db-mcp keychain delete <name>       # remove a stored connection
db-mcp test                         # connect using the DB_* vars in the environment
db-mcp serve                        # serve MCP over stdio by hand (see below)
```

### Server mode vs the CLI

One binary does both, and it decides by looking at **stdin**:

| Invocation | What happens |
|------------|--------------|
| `db-mcp` launched by an MCP client (stdin is a pipe) | serves MCP over stdio |
| `db-mcp` typed in a terminal (stdin is a TTY) | prints the overview screen |
| `db-mcp <command>` | runs the CLI |
| `db-mcp serve` | serves MCP over stdio regardless |

So `.mcp.json` keeps working untouched — a spawned process never has a TTY —
while typing `db-mcp` gets you the command list instead of a mute JSON-RPC
stream. The same screen is available as `db-mcp --help`, and any single command
explains itself with `db-mcp <command> --help`.

`add` prompts for the database type, host, port, user, password, database (or
Oracle SID) and a connection name, assembles the DSN, **offers to connect and
verify it before storing**, and prints the exact `.mcp.json` snippet to paste.
The password prompt does not echo. Only the DSN is stored; the driver and
permissions live in `.mcp.json`.

`update` is how you rotate credentials later: pick the connection, type the new
values, done — no `.mcp.json` change.

### Testing a connection

`db-mcp keychain test <name>` reads that entry's DSN, connects, and reports the
server version and latency — or the driver's own error. The driver is inferred
from the DSN's URL scheme, so there is nothing to specify. The secret is never
printed; only `host:port/database` is shown.

`db-mcp test` does the same for whatever `DB_*` variables are in the
environment, which is how you debug a project's `.mcp.json` directly:

```sh
db-mcp test                                          # uses the ambient DB_* vars
DB_DRIVER=postgres DB_DSN_CMD='...' db-mcp test      # or set them inline
```

Both exit non-zero on failure, so they work in a script.

### Renaming a stored connection

macOS `security` has no rename. `db-mcp keychain rename old new` copies the
secret to the new service name, **verifies the copy reads back intact**, and
only then deletes the original — so an interrupted rename never loses the
credential. It refuses if the new name already exists, and prints the updated
`DB_DSN_CMD` line to paste into `.mcp.json`.

### Storing a DSN by hand

If you prefer not to use the CLI:

```sh
security add-generic-password -U -a navy-dev -s db-mcp/navy-dev -w 'oracle://user:pass@host:1521/service'
```

The `security` shell-out reads the item without a GUI prompt (the ACL is on the
`security` binary, not on db-mcp).

### DSN formats to store in the Keychain

| Driver | DSN |
|--------|-----|
| postgres | `postgres://user:pass@host:5432/db` |
| sqlserver | `sqlserver://user:pass@host:1433?database=db` |
| oracle (service) | `oracle://user:pass@host:1521/service` |
| oracle (SID) | `oracle://user:pass@host:1521/?SID=ORCL` |

These are the same strings the Go build wrote, so existing Keychain entries keep
working untouched. Verify a new one with `db-mcp keychain test <name>`.

SQL Server accepts extra options in the query string, e.g.
`?database=db&encrypt=true&trustservercertificate=true`. Encryption defaults to
off, matching the Go driver's default; the TDS login packet is encrypted either
way.

### Environment variables

| Var | Meaning | Default |
|-----|---------|---------|
| `DB_DRIVER` | `postgres` \| `sqlserver` \| `oracle` | required |
| `DB_DSN_CMD` | command whose stdout is the **full DSN** (e.g. macOS Keychain) | — |
| `DB_DSN` | full DSN inline (prefer `DB_DSN_CMD`) | — |
| `DB_PERMISSIONS` | comma list of `read,create,update,delete` | `read` |
| `DB_MAX_ROWS` | max rows returned per query | `500` |
| `DB_QUERY_TIMEOUT` | per-query timeout (Go-style duration, e.g. `30s`, `1m30s`) | `30s` |
| `DB_ALLOW_UNFILTERED_WRITES` | allow `UPDATE`/`DELETE` with no top-level `WHERE` | `false` |
| `DB_AUDIT_PATH` | audit log path | `<UserConfigDir>/db-mcp/audit.jsonl` |
| `DB_AUDIT_DISABLED` | set true to disable auditing | `false` |

`DB_DSN`/`DB_DSN_CMD` are mutually exclusive and cannot be combined with
`DB_PASSWORD`/`DB_PASSWORD_CMD`.

### Discrete-field mode (alternative to a DSN)

Instead of a DSN you can supply the parts and let the server assemble the
connection string. The password can still come from the Keychain via
`DB_PASSWORD_CMD`:

`DB_HOST`, `DB_PORT` (default 5432 / 1433 / 1521), `DB_USER`,
`DB_PASSWORD` **or** `DB_PASSWORD_CMD`, `DB_NAME` (Oracle: service name) **or**
`DB_ORACLE_SID`.

## Tools

The tools operate on the one configured database — there is no connection
parameter.

- **`query`** `{ sql }` — run one SQL statement. Reads return JSON rows (capped at
  `DB_MAX_ROWS`); writes return `rows_affected`.
- **`list_tables`** `{ schema? }` — tables **and views**, with a `table_type` per row.
- **`describe_table`** `{ table, schema? }` — columns, primary/unique constraints,
  foreign keys (both directions) and indexes. A table it cannot find is an error
  (`table "X" not found; try search_schema`).
- **`search_schema`** `{ pattern, type?, schema? }` — find tables and/or columns by
  case-insensitive name substring (`type`: `table` | `column`; SQL LIKE wildcards
  pass through).
- **`explain`** `{ sql }` — the engine's plan for a read-only statement without
  executing it (`EXPLAIN` / `EXPLAIN PLAN FOR` + `DBMS_XPLAN` / `SET SHOWPLAN_ALL`).
  Oracle needs `PLAN_TABLE` available to the user.

The introspection tools require `read` permission.

`DB_MAX_ROWS` bounds what is **fetched**, not merely what is returned: reads
go through a server-side cursor (Postgres), a row stream that is cancelled at
the cap (SQL Server) or a fetch of at most one row past the cap (Oracle), so
`SELECT *` against a large table stays cheap.

## Audit log

Every statement the agent authors (the `query` and `explain` tools) is appended
to a JSONL audit file — reads and writes, successes and failures — with
timestamp, connection, classified operation, SQL text, row counts and duration.
Fixed catalog queries from the introspection tools and statements denied by the
permission gate (never executed) are not logged. No rotation is built in; the
file is plain JSONL for external tools to rotate.

## How permissions are enforced

Each statement is classified and rejected unless every operation it performs is
in `DB_PERMISSIONS`:

- Comments, string/identifier literals, and (on Postgres) `$tag$…$tag$`
  dollar-quoted bodies are blanked first, so a keyword or semicolon hidden
  inside one can't slip through. **Only one statement per call.**
- The leading verb maps to the operation: `SELECT`→read, `INSERT`→create,
  `UPDATE`→update, `DELETE`→delete.
- `WITH` statements are walked structurally: each CTE body and the main
  statement are classified separately, so a data-modifying CTE
  (`WITH x AS (DELETE … RETURNING …) SELECT …`) needs both `read` and `delete`,
  while write verbs appearing as identifiers or in `FOR UPDATE` row locks do
  not trip the gate.
- `UPDATE`/`DELETE` with no top-level `WHERE` clause is denied unless
  `DB_ALLOW_UNFILTERED_WRITES` is set (a `WHERE` inside a subquery does not count).
- Anything that isn't plain CRUD — DDL (`CREATE`/`ALTER`/`DROP`/`TRUNCATE`),
  `MERGE`, `SELECT … INTO`, stored-proc `EXEC`/`CALL` — is always denied,
  including as the main statement after a CTE.

### Use a least-privilege DB user (important)

The permission gate is a guardrail, not a sandbox. The real boundary is the
database's own privileges — connect with an account that only holds the grants you
intend, so even a missed edge case can't do harm:

```sql
-- PostgreSQL, read-only
CREATE USER app_ro WITH PASSWORD '...';
GRANT CONNECT ON DATABASE appdb TO app_ro;
GRANT USAGE ON SCHEMA public TO app_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO app_ro;
```

## Limitations

- Supports PostgreSQL, SQL Server, Oracle (see [Supported database
  versions](#supported-database-versions)). MySQL/SQLite would each need a new
  adapter under `src/db/`.
- DDL, `TRUNCATE`, `MERGE`, and stored procedures are deliberately denied.
- `INSERT … ON CONFLICT DO UPDATE` classifies as create only (upsert semantics
  are a future scope call).
- The agent inlines literal values in SQL (no separate bound-parameter argument yet).
- Oracle connects by host+port with service name or SID (no wallets / TNS aliases
  yet); `list_tables` excludes materialized views.
- The audit log has no built-in rotation and is not fsync'd per line.
- The keychain CLI is macOS-only (it shells out to `security`); the MCP server
  itself runs anywhere the binary builds.

### Differences from the Go build

Two driver-level behaviours differ, both deliberate:

- **Postgres `bigint`/`numeric` arrive as strings**, where Go's pgx returned
  integers. Keeping the string avoids silent precision loss when a client reads
  a value beyond 2^53 into a double during JSON parsing.
- **Timestamps render in UTC** (`2026-07-29T12:34:56.000Z`) rather than with a
  local offset. Same instant, different spelling.

### Differences from the TypeScript build (0.5.0)

1.0.0 is a port of the TypeScript build and behaves like it: the same command
and routing, every `DB_*` variable, the same five tools (names, descriptions,
input schemas, validation, error texts and JSON output), the same audit lines,
and the same CLI prompts, messages and exit codes. These differences are
deliberate:

- **Error wording from the drivers.** Errors raised by tokio-postgres, tiberius
  or the oracledb crate keep their own wording, e.g. `error connecting to
  server: Connection refused (os error 61)` where node-postgres said `connect
  ECONNREFUSED 127.0.0.1:1`. Messages the server sends are unchanged on
  Postgres and SQL Server; Oracle's `ORA-` messages come without
  node-oracledb's `Help:` line, and a failed Oracle connection attempt reports
  about a second later. File errors use the OS's wording (`Permission denied
  (os error 13)` rather than `EACCES`), an error with no message at all reads
  `Error`, and a failed `security add-generic-password` that wrote nothing to
  stderr shows `<dsn>` where the TypeScript showed the secret itself.
- **Unusual Postgres values.** Types without a decoding rule (ranges, bit
  strings, `tsvector`, composites, the other geometric types, arrays of
  those, ...) render as `<unsupported type NAME>` where the TypeScript returned
  their text form. `money` is formatted as `$1,234.56`, assuming two fraction
  digits and a C or en_US `lc_monetary`. Instants beyond ±262,142 years count
  as invalid dates. A `json`/`jsonb` value nested deeper than 512 levels fails
  with `a json value nested deeper than 512 levels`, and a lone UTF-16
  surrogate escape in a `json` value comes back as U+FFFD.
- **Unusual SQL Server values.** tiberius decodes every type, so nothing
  renders as a placeholder, but CLR types (`geography`, `geometry`,
  `hierarchyid`) come back as the hex of their bytes (`0x...`) where the
  TypeScript parsed `geography` and `geometry` into objects, and malformed
  UTF-16 in `nvarchar` data reads as U+FFFD.
- **Unusual Oracle values.** `NCLOB` renders as text and `BLOB` as hex, like
  other binary values (the TypeScript failed the whole result on them);
  interval, `VECTOR`, `REF CURSOR` and object values render as
  `<unsupported type DB_TYPE_...>`; `XMLTYPE` columns fail the query with
  `unsupported database type DB_TYPE_XMLTYPE`; objects in `JSON` columns list
  their keys in name order, not stored order; `NUMBER`'s positive infinity
  reads as `1e125`, not `1e126`.
- **Binary values** (Postgres `bytea`, SQL Server `binary`/`varbinary` and
  CLR types, Oracle `RAW`, `LONG RAW` and `BLOB`) come back as `0x` and
  upper-case hex, e.g. `"0xDEADBEEF"`. The TypeScript decoded them as UTF-8,
  which turned invalid bytes into U+FFFD and lost them. The 8192-byte cell cap
  applies to the hex string. Binary inside arrays and inside Oracle `JSON`
  documents keeps the `{"type": "Buffer", "data": [...]}` form.
- **Large decimals.** SQL Server `decimal`/`numeric` and Oracle `NUMBER`
  values with more than 15 significant digits come back as their exact
  decimal text, e.g. `"99999999999999999999999999999999999999"` or
  `"123456789012.345678"`, where the TypeScript returned a rounded number
  (`1e+38`). Values with 15 or fewer significant digits stay numbers (for
  SQL Server, the double nearest the exact value, so 0.1 in `decimal(38,38)`
  is `0.1`, where the TypeScript gave `0.09999999999999999`), and so do
  numbers inside Oracle `JSON` documents. Postgres `numeric` and SQL Server
  `bigint` were already strings.
- **`describe_table` on a missing table** returns an error, `table "X" not
  found; try search_schema` (or `table "X" not found in schema "Y"; try
  search_schema` when a schema was given), where the TypeScript returned five
  empty sections.
- **Postgres connections.** Only the `ssl` and `sslmode` DSN options are
  honoured: `sslrootcert`, `sslcert`, `sslkey`, `uselibpqcompat=true` and
  `sslnegotiation=direct` fail with `postgres DSN option "<name>" is not
  supported`, other options are ignored, and `PG*` environment variables and
  `~/.pgpass` are not read. TLS certificates are verified against the macOS
  trust store, not Node's CA bundle. A query timeout under 1 ms is 1 ms (the
  TypeScript sent 0, meaning none), and waiting for a free pool connection has
  no 10-second limit.
- **SQL Server connections.** Writes run through `sp_executesql`, the only way
  tiberius reports row counts, so a temp table a write creates ends with it.
  Catalog parameters are named `@P1`/`@P2` (were `@p1`/`@p2`). A connection
  whose request was cancelled (a cap or a timeout) is usually closed rather
  than reused.
- **Oracle connections.** The connection hints (the 10G verifier, `ORA-28040`)
  are applied whenever a connection is opened for a call; the TypeScript only
  applied them when the pool was created, where they could not fire. The pool
  has no idle timeout: idle connections stay open and each one is pinged when
  reused, and closing waits for calls still running.
- **Concurrent first calls** made while the connection fails to open each retry
  instead of sharing one failure.
- **Prompts.** When input ends before a required answer, a valid choice or a
  valid port, the command stops with `input ended before every question was
  answered` (exit 1); the TypeScript asked again forever. Ports above 65535 are
  rejected and asked for again. On a terminal the password is read from
  `/dev/tty` with echo off.
- **Help and argument errors.** Per-command help (`db-mcp keychain --help`,
  `db-mcp help keychain`) and the layout of argument errors come from clap;
  exit codes and streams are kept, and the overview screen still matches the
  TypeScript character for character. `db-mcp help keychain add` shows
  `add`'s help (the TypeScript showed `keychain`'s), and `--help` or
  `--version` given together with an argument error reports the error and
  exits 1.
- **Malformed MCP requests** (e.g. `"arguments": null`) and unknown JSON-RPC
  methods are answered by rmcp's own handling and wording.
- **The smoke harness** takes the `db-mcp` binary to run (by default the one
  next to it) rather than a script, and reports setup failures in Rust's
  wording.

## Layout

```
src/
  main.rs             entry — piped bare launch serves MCP, anything else is the CLI
  lib.rs              the library behind both binaries; VERSION
  server.rs           serves MCP over stdio (rmcp)
  tools.rs            the 5 MCP tools
  permissions.rs      SQL classifier and permission gate  ← security-critical
  config.rs           DB_* env -> ResolvedConfig
  connection.rs       lazy connection; DSN from DB_DSN_CMD, DB_DSN or the fields
  audit.rs            JSONL auditor
  dsn.rs              build/parse the three DSN formats
  drivers.rs          driver names, aliases and default ports
  duration.rs         Go-style durations for DB_QUERY_TIMEOUT
  keychain.rs         macOS `security` shell-out
  paths.rs            per-user config directory
  errors.rs           error messages worth showing
  js.rs               JavaScript string semantics (trim, \s, UTF-16 length)
  json.rs             JSON output byte for byte as JSON.stringify(v, null, 2)
  db/
    mod.rs            result model and the DbAdapter seam
    rows.rs           row and byte caps
    normalize.rs      cell caps and value normalisation
    pool.rs           small async connection pool
    postgres.rs       PostgreSQL adapter (tokio-postgres)
    pg_values.rs      Postgres value decoding
    mssql.rs          SQL Server adapter (tiberius)
    oracle.rs         Oracle adapter (oracledb crate)
    oracle_values.rs  Oracle value conversion and connection hints
  cli/
    mod.rs            launch routing and the clap command tree
    help.rs           the overview screen
    style.rs          colour detection and escape codes
    logger.rs         console output
    prompt.rs         interactive prompts
    keychain.rs       keychain add/update/list/rename/test/delete
    probe.rs          connection tests
  bin/smoke.rs        integration harness: an MCP client that drives db-mcp
tests/
  cli.rs              the binary's CLI end to end
  server.rs           the MCP server end to end over JSON-RPC
```

## Test

```sh
cargo test                                  # hermetic: no Docker, network or Keychain
cargo clippy --all-targets -- -D warnings
```

`cargo test` covers the classifier (security-critical core), config parsing,
DSN round-trips, value decoding, cell caps, keychain parsing, error formatting,
the CLI and the MCP server end to end.

The adapters also have live tests, ignored by default, that run against the
containers in [Checking other database versions](#checking-other-database-versions).
Each reads its DSN from an environment variable; always run them with a module
filter:

```sh
TZ=America/New_York DB_MCP_TEST_PG_DSN=postgres://postgres:smoke@127.0.0.1:55432/postgres \
    cargo test --lib db::postgres -- --ignored
DB_MCP_TEST_MSSQL_DSN='sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master' \
    cargo test --lib db::mssql -- --ignored
TZ=America/New_York DB_MCP_TEST_ORACLE_DSN=oracle://smoke:smoke@127.0.0.1:51521/FREEPDB1 \
    cargo test --lib db::oracle -- --ignored
```

**Never run `cargo test -- --ignored` without a filter:**
`keychain::tests::live_round_trip` writes to (and deletes from) your login
Keychain.

### Smoke harness

`src/bin/smoke.rs` builds a second binary, `smoke`, that launches `db-mcp`
over stdio as a real MCP client and runs twelve steps against a live database:
every tool, an insert, a database error, and four statements the permission
gate must deny. It runs the `db-mcp` next to it and passes on the `DB_*`
variables, so build both and configure it like the server:

```sh
docker run -d --name db-mcp-smoke-pg -p 55432:5432 -e POSTGRES_PASSWORD=smoke postgres:16
until docker exec db-mcp-smoke-pg pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1; do sleep 1; done
docker exec db-mcp-smoke-pg psql -U postgres -v ON_ERROR_STOP=1 -c "CREATE TABLE widgets (id int primary key, name text); CREATE TABLE gadgets (id int primary key, widget_id int references widgets(id), label text unique); CREATE INDEX gadgets_widget_idx ON gadgets (widget_id); INSERT INTO widgets VALUES (1, 'one'), (2, 'two');"

cargo build --release && env DB_DRIVER=postgres DB_HOST=127.0.0.1 DB_PORT=55432 \
    DB_USER=postgres DB_PASSWORD=smoke DB_NAME=postgres \
    DB_PERMISSIONS=read,create DB_AUDIT_DISABLED=true target/release/smoke
```

It prints `ALL OK`, or `SMOKE FAIL: ...` on stderr with exit 1. Set `DB_DSN`
(or `DB_DSN_CMD`) instead of the discrete fields to exercise the full-DSN path,
and pass a path (`target/release/smoke <path-to-db-mcp>`) to test another
binary. Prerequisites: a `widgets(id, name)` table and `read,create` but
**not** delete — the harness asserts the delete, drop, unfiltered-delete and
multi-statement steps are denied. `DB_AUDIT_DISABLED=true` keeps the run out of
your audit log. It inserts `id = 99`, so delete that row between runs:

```sh
docker exec db-mcp-smoke-pg psql -U postgres -c "DELETE FROM widgets WHERE id = 99"
```

### Checking other database versions

The same harness is how the support matrix above was established. SQL Server
(allow a minute or two to start, longer under emulation on Apple silicon):

```sh
docker run -d --name db-mcp-smoke-mssql -p 51433:1433 -e ACCEPT_EULA=Y \
    -e 'MSSQL_SA_PASSWORD=Smoke!Passw0rd' mcr.microsoft.com/mssql/server:2019-latest
sqlcmd() { docker exec db-mcp-smoke-mssql /opt/mssql-tools18/bin/sqlcmd -C -S localhost -U sa -P 'Smoke!Passw0rd' -b "$@"; }
until sqlcmd -Q "SELECT 1" >/dev/null 2>&1; do sleep 2; done
sqlcmd -Q "CREATE TABLE widgets (id int primary key, name nvarchar(100)); CREATE TABLE gadgets (id int primary key, widget_id int references widgets(id), label nvarchar(100) unique); CREATE INDEX gadgets_widget_idx ON gadgets (widget_id); INSERT INTO widgets VALUES (1, N'one'), (2, N'two');"

env DB_DRIVER=sqlserver DB_DSN='sqlserver://sa:Smoke!Passw0rd@127.0.0.1:51433?database=master' \
    DB_PERMISSIONS=read,create DB_AUDIT_DISABLED=true target/release/smoke
sqlcmd -Q "DELETE FROM widgets WHERE id = 99"     # between runs
```

Oracle (the first start takes a few minutes):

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
printf 'DELETE FROM widgets WHERE id = 99;\nCOMMIT;\n' | docker exec -i db-mcp-smoke-ora sqlplus -s smoke/smoke@//localhost/FREEPDB1     # between runs
```

For another version, change the image: any `postgres` tag,
`mcr.microsoft.com/mssql/server:2022-latest`, or `gvenzl/oracle-xe:21-slim`
and `gvenzl/oracle-xe:18-slim`, whose service is `XEPDB1` instead of
`FREEPDB1`. A version that passes all twelve steps behaves identically to the
ones in the table. Remove the containers afterwards:

```sh
docker rm -f db-mcp-smoke-pg db-mcp-smoke-mssql db-mcp-smoke-ora
```
