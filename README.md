# db-mcp

Run SQL and explore schemas from an MCP client on macOS or Linux. Each `db-mcp`
process serves **one PostgreSQL, SQL Server or Oracle database over stdio**.
It defaults to read access, opens connections on demand and uses the project's
environment for configuration.

Upgrading from 1.x? See the [v2 migration notes](CHANGELOG.md).

## Quick start

Install from this checkout with Rust 1.89 or later. Linux builds need a C
toolchain, `pkg-config` and the OpenSSL development headers (`libssl-dev` on
Ubuntu). The Rust database drivers need neither ODBC nor Oracle Instant Client.

```sh
cargo install --locked --path . --bin db-mcp
db-mcp --version
```

Choose a **least-privilege database account**. On macOS, store its connection
string in Keychain and test it:

```sh
db-mcp keychain add billing-dev
db-mcp keychain test billing-dev
```

Copy the printed configuration into the project's `.mcp.json`. For example:

```json
{
  "mcpServers": {
    "billing": {
      "command": "db-mcp",
      "env": {
        "DB_DRIVER": "postgres",
        "DB_LABEL": "billing-dev",
        "DB_PERMISSIONS": "read",
        "DB_DSN_CMD": "/usr/bin/security find-generic-password -s db-mcp/billing-dev -w"
      }
    }
  }
}
```

On Linux, replace `DB_DSN_CMD` with a noninteractive secret-manager command
such as `pass show billing/dev/dsn` that prints only the URL. Ensure the
client can locate both executables. Review project configuration before
trusting it: credential commands run as your OS user.

Restart the MCP client and ask it to list the schemas, describe a table, or
find a join between two tables. To use another database, add another server
entry with its own credentials and permissions.

## Tools

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_schemas` | None | Visible schemas or owners and default indicators |
| `list_tables` | Optional `schema` | Tables and views, with estimates and comments where available |
| `describe_table` | `table`, optional `schema` | Columns, types, keys, checks, indexes, incoming and outgoing foreign keys |
| `search_schema` | `pattern`, optional `type` (`table` or `column`) and `schema` | Case-insensitive substring matches; `%` and `_` are wildcards |
| `find_relationships` | `from_table`, `to_table`, optional `from_schema`, `to_schema`, `max_depth` (1–6, default 3) | A shortest path through visible declared foreign keys in either direction |
| `explain` | `sql` | Estimated execution plan for a single read statement |
| `query` | `sql`, optional `max_rows`, `format`, `expected_rows_affected` | Returned rows and, for successful writes, commit status and a count when reliable |

Catalog tools and `explain` require `read`. Qualify ambiguous names with the
schema argument. Oracle normally uses the connected owner and uppercase
identifiers. Catalog results depend on the account's privileges, engine
version and available statistics. An estimate can be missing or stale.

`find_relationships` groups composite keys into ordered column pairs. For
example, `{"from_table":"orders","to_table":"products","max_depth":2}` can
find the bridge through `order_items`. Inspect `path`, `columns` and
`direction`; `join_sql` is a sketch to review for quoting and cardinality.
The tool never executes it. If the input catalog was truncated, the warning
also applies to the completeness of composite keys. A missing path can mean
that a constraint was hidden, absent or beyond the depth or result limits.

### Reading results

Successful calls include MCP `structuredContent` and the same JSON as
minified text. Tool definitions include input and output schemas and
read-only/destructive hints. Unknown input keys are rejected, including
misspelled write guards.

```json
{"sql":"SELECT id, name FROM widgets ORDER BY id","format":"compact","max_rows":1}
```

```json
{"columns":["id","name"],"rows":[[1,"one"]],"row_count":1,"truncated":true,"truncated_reason":"row limit"}
```

The default `objects` format would return `{"id":1,"name":"one"}` for the
row. `compact` aligns values with `columns`. The per-call `max_rows` can only
lower the configured limit. `row_count` counts displayed rows. A sectioned
result has separate counts. The total byte limit applies to the whole JSON
value, including all its sections, escaped strings, column names and
truncation metadata. The JSON-RPC envelope and the second MCP representation
add transport overhead. If the metadata alone exceeds the limit, the server
can omit columns or return a truncation summary retaining commit information.

- Repeated projection names receive collision-free suffixes such as `id_1`.
  Explicit aliases make downstream queries easier to maintain.
- Large integers and high-precision decimals can be strings, including in
  nested JSON. Non-finite floats use strings. Binary data uses `0x` hex.
- Calendar dates and zone-free timestamps retain their original fields.
  A zone-free timestamp carries no implied UTC offset.
- Oversized text, binary, array and JSON cells become UTF-8 previews with a
  byte-count marker. The marker follows the preview limit. The driver may
  still need to decode a large value before it can be shortened.

## Write safety

Grant only the operations the project needs: `read` for reads, `create` for
`INSERT`, `update` for `UPDATE`, and `delete` for `DELETE`. `create` does
not authorize DDL. The dialect-aware scanner checks one statement per call,
including CTEs, before opening the database. DDL, procedural blocks, `MERGE`,
transaction control and `SELECT INTO` are refused. PostgreSQL
`ON CONFLICT DO UPDATE` requires both `create` and `update`. `INSERT … SELECT`
and returned DML values do not independently require `read`.

`UPDATE` and `DELETE` require a top-level `WHERE` by default. **`WHERE 1=1`
still qualifies.** Use a server-side cap such as `DB_MAX_ROWS_AFFECTED=5`
and supply an exact count when you know it:

```json
{"sql":"UPDATE widgets SET name='new' WHERE id=7 RETURNING id","expected_rows_affected":1}
```

Both row guards apply before commit on the same database transaction.
A mismatch rolls back. Guarded operations that cannot provide a reliable
count, including data-modifying CTEs, fail closed. A display limit never
limits a write. A write may need to consume rows beyond that limit to
obtain the final count. Counts describe direct effects; triggers, cascades,
sequences and external side effects can behave differently.

Each successful mutation commits independently and reports `committed:true`.
There are no cross-call transactions. If cancellation, a timeout or a lost
connection makes the commit outcome unknown, **inspect the database before
retrying**. The server never replays a failed write.

The scanner is a guardrail. Functions called in a `SELECT` can have side
effects; database privileges remain the security boundary. Treat data,
comments and errors returned from databases as untrusted input.

## Connection settings

`DB_DRIVER` is required: `postgres` (`postgresql`), `sqlserver` (`mssql`) or
`oracle`. Supply exactly one full URL source, `DB_DSN_CMD` or `DB_DSN`, or
use separate connection fields. Percent-encode credentials in URLs.

| Driver | Example URL with placeholders |
| --- | --- |
| PostgreSQL | `postgres://user:pass@host:5432/db?sslmode=require` |
| SQL Server | `sqlserver://user:pass@host:1433?database=db&encrypt=true` |
| Oracle service | `oracle://user:pass@host:1521/service` |
| Oracle SID | `oracle://user:pass@host:1521/?SID=ORCL` |

For separate fields set `DB_HOST`, `DB_USER`, `DB_NAME`, optionally `DB_PORT`
(defaults above), and either `DB_PASSWORD_CMD` or `DB_PASSWORD`. Oracle
accepts `DB_ORACLE_SID` in place of `DB_NAME`. Password settings cannot be
combined with a full DSN. Prefer commands over storing plaintext secrets in
project files.

Commands use `/bin/sh -c` with closed input, a 1 MiB stdout limit and a
timeout. Trailing line breaks are stripped. Errors omit the command, stdout
and stderr. Credentials are resolved on open, then reused with the pool.
After a recognized login rejection, the next call reopens with fresh
command credentials. Restart the server to force an immediate refresh.

### Engine notes

- **PostgreSQL** (`tokio-postgres`): use `sslmode=require` for verified TLS.
  `prefer`, `verify-ca` and `verify-full` also require verification here.
  An omitted TLS setting or `sslmode=disable` uses plain TCP. `no-verify`
  disables certificate checks. Custom root and client certificate options
  are unsupported. Read-only configurations use read-only transactions;
  locking reads such as `FOR UPDATE` may fail. The adapter uses portals,
  server-side statement timeouts and cancellation requests. Errors can
  include SQLSTATE, position and a hint.
- **SQL Server** (`tiberius`): specify `encrypt=true` for encrypted transport.
  `trustservercertificate=true` bypasses certificate validation. Named
  instances use `instance` or `instancename` and SQL Browser. `explain`
  requires `SHOWPLAN` access. The adapter drains `OUTPUT` and checks
  `ROWCOUNT_BIG()` in the same batch before commit. `OUTPUT INTO` adds
  a second write, so it cannot use a row guard. Chunked `FOR JSON` and
  `FOR XML` output has a 1 MiB safety limit when both byte caps are off.
- **Oracle** (pinned `oracledb` Thin beta): direct service or SID connections
  only. Wallets and TNS aliases are unsupported. Prefer standard unquoted
  names. `RETURNING INTO` requires client binds and is refused. `explain`
  needs `PLAN_TABLE` and `DBMS_XPLAN`. Catalog sections share a checkout.
  The blocking driver has no public break handle: cancelled calls can hold
  a slot until socket I/O returns. Workers recheck cancellation before commit.

### Limits and auditing

| Variable | Default | Effect |
| --- | --- | --- |
| `DB_LABEL` | Unset | Non-secret display and audit name, up to 128 bytes on one line |
| `DB_PERMISSIONS` | `read` | Comma-separated CRUD permissions |
| `DB_ALLOW_UNFILTERED_WRITES` | `false` | Allow `UPDATE` and `DELETE` without `WHERE` |
| `DB_MAX_ROWS_AFFECTED` | Unset | Maximum direct affected count, including zero |
| `DB_MAX_ROWS` | `500` | Positive row limit per result set |
| `DB_MAX_CELL_BYTES` | `8192` | Bytes per preview, minimum 64; zero disables |
| `DB_MAX_RESULT_BYTES` | `262144` | Bytes per JSON result, minimum 1024; zero disables |
| `DB_RESULT_FORMAT` | `objects` | Default row format, `objects` or `compact` |
| `DB_QUERY_TIMEOUT` | `30s` | Shared MCP deadline across connection, checkout and database work |
| `DB_SECRET_TIMEOUT` | `15s` | Additional time limit on each credential command |
| `DB_AUDIT_SQL` | `metadata` | `full` includes SQL and error messages, which may contain secrets |
| `DB_AUDIT_DENIED` | `true` | Include permission and preflight denials |
| `DB_AUDIT_PATH` | Platform default | JSONL log file |
| `DB_AUDIT_DISABLED` | `false` | Disable auditing |

Durations accept values such as `500ms`, `30s` and `1m30s`. Use positive
durations no greater than 2,147,483,647 milliseconds.

`query` and `explain` events record the driver, connection (`default` when
unlabelled), operation, request ID, outcome, elapsed time and available
counts and truncation status. A write's `started` and terminal events share
an ID. A lone `started` event calls for investigation. Successful catalog
lookups and result data are omitted. Auditing creates files with mode `0600`
and reopens them for each append, allowing external rotation. Startup checks
writability; subsequent log failures go to stderr.

- macOS: `~/Library/Application Support/db-mcp/audit.jsonl`
- Linux: `${XDG_CONFIG_HOME:-$HOME/.config}/db-mcp/audit.jsonl`

## CLI

With piped input and no arguments the binary serves MCP. In a terminal it
shows help. `db-mcp serve` forces stdio mode. The CLI reads the environment
of the calling process. It does not load `.mcp.json` itself.

```sh
DB_DRIVER=postgres DB_DSN_CMD='pass show billing/dev/dsn' db-mcp doctor
DB_DRIVER=postgres DB_DSN_CMD='pass show billing/dev/dsn' db-mcp test
```

`doctor` checks configuration, credential resolution, database access and
audit settings. `test` probes a connection. Both can contact the database.
For macOS Keychain entries under `db-mcp/<name>`:

| Command | Action |
| --- | --- |
| `db-mcp keychain add [name]` | Build a URL interactively, optionally test, then store and print client settings |
| `db-mcp keychain update [name]` | Edit an existing connection or rotate credentials |
| `db-mcp keychain list` | List stored names |
| `db-mcp keychain test [name]` | Test a stored URL |
| `db-mcp keychain rename [old] [new]` | Verify the copy before deleting the original |
| `db-mcp keychain delete [name]` | Confirm removal |

## Development and local CI

```sh
scripts/check.sh                 # formatting, Clippy, rustdoc and offline tests
cargo build --locked --release --bin db-mcp
scripts/live.sh postgres         # Docker, PostgreSQL 16
```

Live tests write data. The script creates a disposable loopback-only
container, checks a random fixture marker, exercises all seven tools over
stdio, runs the matching adapter tests and removes the container. Avoid an
unfiltered `cargo test -- --ignored`: the database tests require disposable
fixtures. macOS CI verifies add, update, list, rename and delete against a
temporary Keychain in a single-use VM. The test checks the default Keychain
path before it writes.
The `smoke` client is available only with `--features smoke`.

Review the [Oracle Free Use Terms](https://www.oracle.com/downloads/licenses/oracle-free-license.html)
or [SQL Server Developer EULA](https://go.microsoft.com/fwlink/?linkid=857698)
before opting into the corresponding fixture:

```sh
DB_MCP_ACCEPT_ORACLE_LICENSE=yes scripts/live.sh oracle
DB_MCP_ACCEPT_MSSQL_EULA=yes scripts/live.sh sqlserver
```

SQL Server 2019 requires native AMD64 Docker. Oracle Free and PostgreSQL
also run on ARM64. GitHub Actions uses the disposable `local-macos` and
`local-linux` runners on trusted branch pushes and manual runs. Linux runs
the minimum Rust version check and PostgreSQL fixture. Manual CI can run
`cargo audit`. The licensed database workflow runs weekly or manually when
the matching repository variables are `yes`. Manual release builds upload
native archives and checksums without publishing a release.

[ISC license](LICENSE)
