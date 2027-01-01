# Changelog

## 2.0.0

### Migrating from 1.x

1. Keep the existing per-project DSN, secret command or connection fields.
   Give each database a non-secret `DB_LABEL` to distinguish audit events.
2. Review the new **256 KiB JSON result limit**. Lower it for small clients
   or set `DB_MAX_RESULT_BYTES=0` to disable it. Cell previews now cover
   nested data. Inspect truncation markers before drawing conclusions.
3. Update consumers to parse JSON instead of comparing text. Successful
   results include structured data and minified text. Repeated names gain
   suffixes, large numbers may be strings, and date-only and zone-free
   values no longer shift with the server process's time zone.
4. Review write permissions. Upserts that update need `create,update`.
   SQL that relied on ambiguous quoting, multiple statements, implicit
   SQL Server batches or ignored tool arguments can now be rejected.
   Oracle DML `RETURNING` is unsupported. Qualify ambiguous table names.
5. Update audit readers for `request_id`, `driver`, `event` and paired
   write events. SQL and raw error text are omitted by default. Only set
   `DB_AUDIT_SQL=full` if the log can safely contain sensitive literals.
   Set `DB_AUDIT_DENIED=false` to omit permission denials.
6. Verify the environment with `db-mcp doctor`, then restart the client.
   The credential command timeout defaults to 15 seconds. The 30-second
   MCP database deadline includes initial connection and pool waits.

### Added and fixed

- `list_schemas` and `find_relationships`, bidirectional composite foreign
  keys, richer column and constraint metadata, and PostgreSQL constraint
  discovery for accounts with only `SELECT`.
- One dialect-aware authorization plan for permissions, mutation status
  and returned rows. Guard writes with `expected_rows_affected` and
  `DB_MAX_ROWS_AFFECTED`. Successful writes report commit status; uncertain
  outcomes require verification before retrying.
- Compact positional results, per-query display limits, MCP annotations
  and schemas, cancellation, and more informative database errors.
- Bounded credential commands, refresh after login failures, safer Keychain
  handling and connection diagnostics.
- macOS and Linux workflows, feature-gated smoke client, disposable database
  fixtures and native release archives. Rust 1.89 remains the minimum.
