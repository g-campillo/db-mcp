//! Additional overview sections attached to clap's root `--help` output:
//! keychain subcommands, getting started, `.mcp.json` snippet, environment
//! variables, DSN formats and served MCP tools.

const KEYCHAIN_COMMANDS: [(&str, &str); 6] = [
    (
        "add [name]",
        "Store a new connection's DSN under db-mcp/<name>",
    ),
    (
        "update [name]",
        "Update an existing connection (prefills fields, rotates password)",
    ),
    ("list", "List stored connection names"),
    ("rename [old] [new]", "Rename a stored connection"),
    (
        "test [name]",
        "Connect using a stored connection and report the result",
    ),
    ("delete [name]", "Remove a stored connection"),
];

const GETTING_STARTED: [&str; 4] = [
    "  1  db-mcp keychain add            store a connection in the macOS Keychain",
    "  2  paste the printed snippet into the project's .mcp.json",
    "  3  db-mcp keychain test <name>    confirm the stored connection works",
    "  4  db-mcp doctor                  verify config, credentials, DB and audit log",
];

const MCP_JSON: [&str; 13] = [
    "  {",
    "    \"mcpServers\": {",
    "      \"db\": {",
    "        \"command\": \"db-mcp\",",
    "        \"env\": {",
    "          \"DB_DRIVER\": \"postgres\",",
    "          \"DB_LABEL\": \"my-app-dev\",",
    "          \"DB_PERMISSIONS\": \"read\",",
    "          \"DB_DSN_CMD\": \"/usr/bin/security find-generic-password -s db-mcp/<name> -w\"",
    "        }",
    "      }",
    "    }",
    "  }",
];

const ENVIRONMENT: [(&str, &str); 17] = [
    ("DB_DRIVER", "postgres | sqlserver | oracle — required"),
    (
        "DB_LABEL",
        "non-secret name shown in tool descriptions and logs",
    ),
    ("DB_DSN_CMD", "command whose stdout is the full DSN"),
    ("DB_DSN", "full DSN inline (prefer DB_DSN_CMD)"),
    (
        "DB_PERMISSIONS",
        "read,create,update,delete (default: read)",
    ),
    ("DB_MAX_ROWS", "rows fetched per query (default: 500)"),
    (
        "DB_MAX_CELL_BYTES",
        "per-cell byte cap, 0 disables (default: 8192)",
    ),
    (
        "DB_MAX_RESULT_BYTES",
        "result payload byte cap, 0 disables (default: 262144)",
    ),
    (
        "DB_MAX_ROWS_AFFECTED",
        "max rows a write may modify (optional)",
    ),
    ("DB_RESULT_FORMAT", "objects | compact (default: objects)"),
    (
        "DB_QUERY_TIMEOUT",
        "per-query timeout, e.g. 1m30s (default: 30s)",
    ),
    (
        "DB_SECRET_TIMEOUT",
        "timeout for DB_DSN_CMD / DB_PASSWORD_CMD (default: 15s)",
    ),
    (
        "DB_ALLOW_UNFILTERED_WRITES",
        "allow UPDATE/DELETE with no WHERE (default: false)",
    ),
    (
        "DB_AUDIT_PATH",
        "audit log (default: <config>/db-mcp/audit.jsonl)",
    ),
    ("DB_AUDIT_SQL", "metadata | full (default: metadata)"),
    ("DB_AUDIT_DENIED", "log denied statements (default: true)"),
    ("DB_AUDIT_DISABLED", "set true to turn auditing off"),
];

const ENVIRONMENT_PARTS: [&str; 2] = [
    "  Instead of a DSN, supply the parts: DB_HOST, DB_PORT, DB_USER,",
    "  DB_PASSWORD | DB_PASSWORD_CMD, DB_NAME (Oracle: service) | DB_ORACLE_SID.",
];

const DSN_FORMATS: [&str; 3] = [
    "  postgres     postgres://user:pass@host:5432/db  (?sslmode=require|no-verify)",
    "  sqlserver    sqlserver://user:pass@host:1433?database=db  (&instance=NAME&encrypt=true&trustservercertificate=true)",
    "  oracle       oracle://user:pass@host:1521/service  (or /?SID=ORCL)",
];

const TOOLS: [&str; 2] = [
    "  query   list_schemas   list_tables   describe_table",
    "  search_schema   find_relationships   explain",
];

const FOOTER: [&str; 3] = [
    "db-mcp <command> --help shows one command's options. Typed in a terminal with",
    "no arguments, db-mcp prints this screen; launched by an MCP client (stdin is a",
    "pipe) it serves MCP over stdio. 'db-mcp serve' forces server mode by hand.",
];

/// Formats the extra sections appended to the root command's clap help output.
pub fn epilogue() -> String {
    let blocks = [
        table("Keychain commands:", &KEYCHAIN_COMMANDS),
        block("Getting started:", &GETTING_STARTED),
        block(
            "Project .mcp.json — the env block is the whole configuration:",
            &MCP_JSON,
        ),
        environment(),
        block("DSN formats stored in the Keychain:", &DSN_FORMATS),
        block("Tools served to the agent:", &TOOLS),
        FOOTER.join("\n"),
    ];
    blocks.join("\n\n")
}

fn table(title: &str, rows: &[(&str, &str)]) -> String {
    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut lines = vec![title.to_owned()];
    for (term, desc) in rows {
        lines.push(format!("  {term:<width$}  {desc}"));
    }
    lines.join("\n")
}

fn environment() -> String {
    let mut out = table("Environment:", &ENVIRONMENT);
    out.push('\n');
    for line in ENVIRONMENT_PARTS {
        out.push('\n');
        out.push_str(line);
    }
    out
}

fn block(title: &str, lines: &[&str]) -> String {
    let mut out = title.to_owned();
    for line in lines {
        out.push('\n');
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epilogue_documents_v2_env_vars_and_tools() {
        let text = epilogue();
        for var in [
            "DB_DRIVER",
            "DB_LABEL",
            "DB_MAX_CELL_BYTES",
            "DB_MAX_RESULT_BYTES",
            "DB_MAX_ROWS_AFFECTED",
            "DB_RESULT_FORMAT",
            "DB_SECRET_TIMEOUT",
            "DB_AUDIT_SQL",
            "DB_AUDIT_DENIED",
        ] {
            assert!(text.contains(var), "missing {var} in epilogue");
        }
        for tool in [
            "query",
            "list_schemas",
            "list_tables",
            "describe_table",
            "search_schema",
            "find_relationships",
            "explain",
        ] {
            assert!(text.contains(tool), "missing tool {tool} in epilogue");
        }
        assert!(text.contains("db-mcp doctor"));
        assert!(text.contains("sslmode=require"));
        assert!(text.contains("instance=NAME"));
    }
}
