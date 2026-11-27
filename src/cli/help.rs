//! The overview screen: what a bare `db-mcp` in a terminal, `db-mcp --help`
//! and `db-mcp help` print. The port of help.ts and of the commander 15
//! help layout it was printed with.
//!
//! The usage line and the option and command lists are generated from the
//! registered clap command tree, so they cannot drift from the commands that
//! exist; the blocks after them are the context a command list cannot give.
//! The layout reproduces commander's `formatHelp` byte for byte: padding,
//! wrapping to the terminal width and colours included.

use clap::{Arg, Command};

use super::style::Style;
use crate::js::{is_js_whitespace, utf16_len};

/// commander's `minWidthToWrap`: text narrower than this is not wrapped.
const MIN_WIDTH_TO_WRAP: usize = 40;
/// Before each item.
const ITEM_INDENT: &str = "  ";
/// Between an item's term and its description.
const SPACER: &str = "  ";

const GETTING_STARTED: [&str; 3] = [
    "  1  db-mcp keychain add            store a connection in the macOS Keychain",
    "  2  paste the printed snippet into the project's .mcp.json",
    "  3  db-mcp keychain test <name>    confirm the stored connection works",
];

const MCP_JSON: [&str; 12] = [
    "  {",
    "    \"mcpServers\": {",
    "      \"db\": {",
    "        \"command\": \"db-mcp\",",
    "        \"env\": {",
    "          \"DB_DRIVER\": \"oracle\",",
    "          \"DB_PERMISSIONS\": \"read,create,update,delete\",",
    "          \"DB_DSN_CMD\": \"security find-generic-password -s db-mcp/<name> -w\"",
    "        }",
    "      }",
    "    }",
    "  }",
];

/// The variables, each shown with its name in colour.
const ENVIRONMENT: [(&str, &str); 9] = [
    ("DB_DRIVER", "postgres | sqlserver | oracle — required"),
    ("DB_DSN_CMD", "command whose stdout is the full DSN"),
    ("DB_DSN", "full DSN inline (prefer DB_DSN_CMD)"),
    (
        "DB_PERMISSIONS",
        "read,create,update,delete (default: read)",
    ),
    ("DB_MAX_ROWS", "rows fetched per query (default: 500)"),
    (
        "DB_QUERY_TIMEOUT",
        "per-query timeout, e.g. 1m30s (default: 30s)",
    ),
    (
        "DB_ALLOW_UNFILTERED_WRITES",
        "allow UPDATE/DELETE with no WHERE (default: false)",
    ),
    (
        "DB_AUDIT_PATH",
        "audit log (default: <config>/db-mcp/audit.jsonl)",
    ),
    ("DB_AUDIT_DISABLED", "set true to turn auditing off"),
];

const ENVIRONMENT_PARTS: [&str; 2] = [
    "  Instead of a DSN, supply the parts: DB_HOST, DB_PORT, DB_USER,",
    "  DB_PASSWORD | DB_PASSWORD_CMD, DB_NAME (Oracle: service) | DB_ORACLE_SID.",
];

const DSN_FORMATS: [&str; 3] = [
    "  postgres     postgres://user:pass@host:5432/db",
    "  sqlserver    sqlserver://user:pass@host:1433?database=db",
    "  oracle       oracle://user:pass@host:1521/service  (or /?SID=ORCL)",
];

const TOOLS: [&str; 1] = ["  query   list_tables   describe_table   search_schema   explain"];

/// Dimmed as one string, so each line is wrapped in the style on its own.
const FOOTER: [&str; 3] = [
    "db-mcp <command> --help shows one command's options. Typed in a terminal with",
    "no arguments, db-mcp prints this screen; launched by an MCP client (stdin is a",
    "pipe) it serves MCP over stdio. 'db-mcp serve' forces server mode by hand.",
];

/// The overview of `cmd` (the root command), wrapped to `help_width`
/// columns: commander's generated help, then the epilogue from help.ts.
/// Blocks have no blank lines of their own and are joined by exactly one.
pub fn overview(cmd: &Command, style: Style, help_width: usize) -> String {
    let mut blocks = nested_commands(cmd, style);
    blocks.extend([
        block(style, "Getting started:", &GETTING_STARTED),
        block(
            style,
            "Project .mcp.json — the env block is the whole configuration:",
            &MCP_JSON,
        ),
        environment(style),
        block(style, "DSN formats stored in the Keychain:", &DSN_FORMATS),
        block(style, "Tools served to the agent:", &TOOLS),
        style.dim(&FOOTER.join("\n")),
    ]);
    // commander writes the epilogue after its own help, which ends in a
    // newline, and adds one more after it.
    format!(
        "{}\n{}\n",
        commander_help(cmd, style, help_width),
        blocks.join("\n\n")
    )
}

/// commander's `formatHelp` for a command with options and subcommands but
/// no arguments of its own: usage, description, options, commands.
fn commander_help(cmd: &Command, style: Style, help_width: usize) -> String {
    let options: Vec<(String, String)> = visible_options(cmd)
        .map(|arg| (option_term(arg), text(arg.get_help())))
        .collect();
    let commands: Vec<(String, String)> = visible_subcommands(cmd)
        .map(|sub| (subcommand_term(sub), text(sub.get_about())))
        .collect();
    let term_width = options
        .iter()
        .chain(&commands)
        .map(|(term, _)| utf16_len(term))
        .max()
        .unwrap_or(0);

    let mut lines = vec![
        format!("{} {}", style.bold("Usage:"), usage(cmd)),
        String::new(),
    ];
    let description = text(cmd.get_about());
    if !description.is_empty() {
        lines.push(box_wrap(&description, help_width));
        lines.push(String::new());
    }
    for (title, items) in [("Options:", &options), ("Commands:", &commands)] {
        if items.is_empty() {
            continue;
        }
        lines.push(style.bold(title));
        lines.extend(
            items
                .iter()
                .map(|(term, desc)| format_item(style, term, term_width, desc, help_width)),
        );
        lines.push(String::new());
    }
    lines.join("\n")
}

/// help.ts's expansion of command groups: commander's list names `keychain`
/// but not what is inside it. One block per subcommand that has visible
/// subcommands of its own; terms are padded inside the colour.
fn nested_commands(cmd: &Command, style: Style) -> Vec<String> {
    visible_subcommands(cmd)
        .filter_map(|group| {
            let members: Vec<&Command> = visible_subcommands(group).collect();
            if members.is_empty() {
                return None;
            }
            let terms: Vec<String> = members.iter().map(|sub| subcommand_term(sub)).collect();
            let width = terms.iter().map(|term| utf16_len(term)).max().unwrap_or(0);
            let title = format!("{} commands:", capitalise(group.get_name()));
            let mut lines = vec![style.bold(&title)];
            lines.extend(members.iter().zip(&terms).map(|(sub, term)| {
                let term = style.cyan(&pad_end(term, width));
                format!("{ITEM_INDENT}{term}{SPACER}{}", text(sub.get_about()))
            }));
            Some(lines.join("\n"))
        })
        .collect()
}

/// The ENVIRONMENT block: each name in colour, the padding after it plain.
fn environment(style: Style) -> String {
    let width = ENVIRONMENT
        .iter()
        .map(|(name, _)| utf16_len(name))
        .max()
        .unwrap_or(0);
    let mut lines = vec![style.bold("Environment:")];
    lines.extend(ENVIRONMENT.iter().map(|(name, desc)| {
        let padding = " ".repeat(width - utf16_len(name));
        format!("{ITEM_INDENT}{}{padding}{SPACER}{desc}", style.cyan(name))
    }));
    lines.push(String::new());
    lines.extend(ENVIRONMENT_PARTS.iter().map(|line| line.to_string()));
    lines.join("\n")
}

/// A bold title over lines that are printed as they are.
fn block(style: Style, title: &str, lines: &[&str]) -> String {
    let mut block = style.bold(title);
    for line in lines {
        block.push('\n');
        block.push_str(line);
    }
    block
}

/// commander's `formatItem`: the term in colour, padded outside the colour
/// to `term_width`, then the description, wrapped into the space left and
/// indented to line up under itself.
fn format_item(
    style: Style,
    term: &str,
    term_width: usize,
    description: &str,
    help_width: usize,
) -> String {
    let styled_term = style.cyan(term);
    if description.is_empty() {
        return format!("{ITEM_INDENT}{styled_term}");
    }
    let padding = " ".repeat(term_width.saturating_sub(utf16_len(term)));
    // The help width can be narrower than the term column, even 0.
    let remaining = help_width
        .checked_sub(term_width + SPACER.len() + ITEM_INDENT.len())
        .filter(|&width| width >= MIN_WIDTH_TO_WRAP);
    let description = match remaining {
        Some(width) if !preformatted(description) => {
            let continuation = format!("\n{}", " ".repeat(term_width + SPACER.len()));
            box_wrap(description, width).replace('\n', &continuation)
        }
        _ => description.to_owned(),
    };
    let description = description.replace('\n', &format!("\n{ITEM_INDENT}"));
    format!("{ITEM_INDENT}{styled_term}{padding}{SPACER}{description}")
}

/// commander's `preformatted`, /\n[^\S\r\n]/: a line break followed by
/// whitespace other than a line break means the text is wrapped by hand.
fn preformatted(s: &str) -> bool {
    s.split('\n').skip(1).any(|line| {
        line.chars()
            .next()
            .is_some_and(|c| is_js_whitespace(c) && c != '\r' && c != '\n')
    })
}

/// commander's `boxWrap`: wraps each line of `s` at whitespace to at most
/// `width` UTF-16 code units, keeping the line breaks already there. A word
/// longer than the width gets a line of its own; the whitespace where a line
/// is broken is dropped. Narrower than 40 columns, `s` comes back as it is.
fn box_wrap(s: &str, width: usize) -> String {
    if width < MIN_WIDTH_TO_WRAP {
        return s.to_owned();
    }
    let mut wrapped: Vec<String> = Vec::new();
    for line in split_lines(s) {
        let mut chunks = chunks(line).into_iter();
        let Some(first) = chunks.next() else {
            wrapped.push(String::new());
            continue;
        };
        let mut current = first.to_owned();
        let mut current_width = utf16_len(first);
        for chunk in chunks {
            let chunk_width = utf16_len(chunk);
            if current_width + chunk_width <= width {
                current.push_str(chunk);
                current_width += chunk_width;
                continue;
            }
            wrapped.push(current);
            let next = chunk.trim_start_matches(is_js_whitespace);
            current = next.to_owned();
            current_width = utf16_len(next);
        }
        wrapped.push(current);
    }
    wrapped.join("\n")
}

/// s.split(/\r\n|\n/).
fn split_lines(s: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = s.split('\n').collect();
    let last = lines.len() - 1;
    for line in &mut lines[..last] {
        if let Some(stripped) = line.strip_suffix('\r') {
            *line = stripped;
        }
    }
    lines
}

/// line.match(/[\s]*[^\s]+/g): each word with the whitespace before it.
/// Whitespace at the end of the line belongs to no chunk.
fn chunks(line: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = line;
    loop {
        let word_start = rest.len() - rest.trim_start_matches(is_js_whitespace).len();
        let word = &rest[word_start..];
        if word.is_empty() {
            return chunks;
        }
        let end = word_start + word.find(is_js_whitespace).unwrap_or(word.len());
        chunks.push(&rest[..end]);
        rest = &rest[end..];
    }
}

/// commander's `commandUsage` for the root command.
fn usage(cmd: &Command) -> String {
    let mut words = vec![cmd.get_name().to_owned()];
    if cmd.get_arguments().any(|arg| !arg.is_positional()) {
        words.push("[options]".to_owned());
    }
    if cmd.has_subcommands() {
        words.push("[command]".to_owned());
    }
    words.extend(cmd.get_positionals().map(argument_term));
    words.join(" ")
}

/// commander's `subcommandTerm`: the name and its arguments. db-mcp's
/// subcommands have no options of their own, so no `[options]`.
fn subcommand_term(cmd: &Command) -> String {
    let mut term = cmd.get_name().to_owned();
    for arg in cmd.get_positionals() {
        term.push(' ');
        term.push_str(&argument_term(arg));
    }
    term
}

/// commander's `humanReadableArgName`, `[name]` or `<name>`. A path of
/// commands after `help` is shown as `[command]`, as commander shows its
/// help command's argument, so there is no `...`.
fn argument_term(arg: &Arg) -> String {
    let name = arg.get_id().as_str();
    if arg.is_required_set() {
        format!("<{name}>")
    } else {
        format!("[{name}]")
    }
}

/// commander's option flags as written: `-V, --version`. db-mcp's options
/// take no values.
fn option_term(arg: &Arg) -> String {
    match (arg.get_short(), arg.get_long()) {
        (Some(short), Some(long)) => format!("-{short}, --{long}"),
        (Some(short), None) => format!("-{short}"),
        (None, Some(long)) => format!("--{long}"),
        (None, None) => arg.get_id().to_string(),
    }
}

fn visible_options(cmd: &Command) -> impl Iterator<Item = &Arg> {
    cmd.get_arguments()
        .filter(|arg| !arg.is_positional() && !arg.is_hide_set())
}

fn visible_subcommands(cmd: &Command) -> impl Iterator<Item = &Command> {
    cmd.get_subcommands().filter(|sub| !sub.is_hide_set())
}

/// An about or help text as plain text, empty when there is none.
fn text(s: Option<&clap::builder::StyledStr>) -> String {
    s.map(ToString::to_string).unwrap_or_default()
}

/// The name with its first letter upper-cased.
fn capitalise(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// String.prototype.padEnd with spaces.
fn pad_end(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(utf16_len(s))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::command;

    const COLOUR: Style = Style { enabled: true };

    /// `node dist/index.js --help 2>/dev/null` from the TypeScript build:
    /// stdout is a pipe, so 80 columns and no colour.
    const TYPESCRIPT_AT_80: &str = r#"Usage: db-mcp [options] [command]

MCP server that runs SQL against PostgreSQL, SQL Server or Oracle —
one process, one database, with per-project permission gating.

Options:
  -V, --version   output the version number
  -h, --help      display help for command

Commands:
  test            Connect using the DB_* variables in the environment
  serve           Serve MCP over stdio — what an MCP client runs
  keychain        Manage connection secrets in the macOS Keychain
  help [command]  display help for command

Keychain commands:
  add [name]          Store a new connection's DSN under db-mcp/<name>
  update [name]       Re-enter an existing connection's credentials (rotation)
  list                List stored connection names
  rename [old] [new]  Rename a stored connection, e.g. one you typed wrong
  test [name]         Connect using a stored connection and report the result
  delete [name]       Remove a stored connection

Getting started:
  1  db-mcp keychain add            store a connection in the macOS Keychain
  2  paste the printed snippet into the project's .mcp.json
  3  db-mcp keychain test <name>    confirm the stored connection works

Project .mcp.json — the env block is the whole configuration:
  {
    "mcpServers": {
      "db": {
        "command": "db-mcp",
        "env": {
          "DB_DRIVER": "oracle",
          "DB_PERMISSIONS": "read,create,update,delete",
          "DB_DSN_CMD": "security find-generic-password -s db-mcp/<name> -w"
        }
      }
    }
  }

Environment:
  DB_DRIVER                   postgres | sqlserver | oracle — required
  DB_DSN_CMD                  command whose stdout is the full DSN
  DB_DSN                      full DSN inline (prefer DB_DSN_CMD)
  DB_PERMISSIONS              read,create,update,delete (default: read)
  DB_MAX_ROWS                 rows fetched per query (default: 500)
  DB_QUERY_TIMEOUT            per-query timeout, e.g. 1m30s (default: 30s)
  DB_ALLOW_UNFILTERED_WRITES  allow UPDATE/DELETE with no WHERE (default: false)
  DB_AUDIT_PATH               audit log (default: <config>/db-mcp/audit.jsonl)
  DB_AUDIT_DISABLED           set true to turn auditing off

  Instead of a DSN, supply the parts: DB_HOST, DB_PORT, DB_USER,
  DB_PASSWORD | DB_PASSWORD_CMD, DB_NAME (Oracle: service) | DB_ORACLE_SID.

DSN formats stored in the Keychain:
  postgres     postgres://user:pass@host:5432/db
  sqlserver    sqlserver://user:pass@host:1433?database=db
  oracle       oracle://user:pass@host:1521/service  (or /?SID=ORCL)

Tools served to the agent:
  query   list_tables   describe_table   search_schema   explain

db-mcp <command> --help shows one command's options. Typed in a terminal with
no arguments, db-mcp prints this screen; launched by an MCP client (stdin is a
pipe) it serves MCP over stdio. 'db-mcp serve' forces server mode by hand.
"#;

    /// The TypeScript build's overview in a 60-column terminal, colour off:
    /// `script -q /dev/null sh -c 'stty cols 60; NO_COLOR=1 node
    /// dist/index.js --help 2>/dev/null' </dev/null | tr -d '\r'` with the
    /// leading ^D^H^H that script echoes removed.
    const TYPESCRIPT_AT_60: &str = r#"Usage: db-mcp [options] [command]

MCP server that runs SQL against PostgreSQL, SQL Server or
Oracle —
one process, one database, with per-project permission
gating.

Options:
  -V, --version   output the version number
  -h, --help      display help for command

Commands:
  test            Connect using the DB_* variables in the
                  environment
  serve           Serve MCP over stdio — what an MCP client
                  runs
  keychain        Manage connection secrets in the macOS
                  Keychain
  help [command]  display help for command

Keychain commands:
  add [name]          Store a new connection's DSN under db-mcp/<name>
  update [name]       Re-enter an existing connection's credentials (rotation)
  list                List stored connection names
  rename [old] [new]  Rename a stored connection, e.g. one you typed wrong
  test [name]         Connect using a stored connection and report the result
  delete [name]       Remove a stored connection

Getting started:
  1  db-mcp keychain add            store a connection in the macOS Keychain
  2  paste the printed snippet into the project's .mcp.json
  3  db-mcp keychain test <name>    confirm the stored connection works

Project .mcp.json — the env block is the whole configuration:
  {
    "mcpServers": {
      "db": {
        "command": "db-mcp",
        "env": {
          "DB_DRIVER": "oracle",
          "DB_PERMISSIONS": "read,create,update,delete",
          "DB_DSN_CMD": "security find-generic-password -s db-mcp/<name> -w"
        }
      }
    }
  }

Environment:
  DB_DRIVER                   postgres | sqlserver | oracle — required
  DB_DSN_CMD                  command whose stdout is the full DSN
  DB_DSN                      full DSN inline (prefer DB_DSN_CMD)
  DB_PERMISSIONS              read,create,update,delete (default: read)
  DB_MAX_ROWS                 rows fetched per query (default: 500)
  DB_QUERY_TIMEOUT            per-query timeout, e.g. 1m30s (default: 30s)
  DB_ALLOW_UNFILTERED_WRITES  allow UPDATE/DELETE with no WHERE (default: false)
  DB_AUDIT_PATH               audit log (default: <config>/db-mcp/audit.jsonl)
  DB_AUDIT_DISABLED           set true to turn auditing off

  Instead of a DSN, supply the parts: DB_HOST, DB_PORT, DB_USER,
  DB_PASSWORD | DB_PASSWORD_CMD, DB_NAME (Oracle: service) | DB_ORACLE_SID.

DSN formats stored in the Keychain:
  postgres     postgres://user:pass@host:5432/db
  sqlserver    sqlserver://user:pass@host:1433?database=db
  oracle       oracle://user:pass@host:1521/service  (or /?SID=ORCL)

Tools served to the agent:
  query   list_tables   describe_table   search_schema   explain

db-mcp <command> --help shows one command's options. Typed in a terminal with
no arguments, db-mcp prints this screen; launched by an MCP client (stdin is a
pipe) it serves MCP over stdio. 'db-mcp serve' forces server mode by hand.
"#;

    #[test]
    fn overview_matches_the_typescript_at_80_columns() {
        assert_eq!(overview(&command(), Style::PLAIN, 80), TYPESCRIPT_AT_80);
    }

    #[test]
    fn overview_matches_the_typescript_at_60_columns() {
        assert_eq!(overview(&command(), Style::PLAIN, 60), TYPESCRIPT_AT_60);
    }

    #[test]
    fn overview_does_not_wrap_in_a_narrow_terminal() {
        // Below commander's minimum of 40 columns nothing wraps, and a width
        // of 0 (an unknown terminal size) must not underflow.
        for width in [0, 30] {
            assert_eq!(
                overview(&command(), Style::PLAIN, width),
                TYPESCRIPT_AT_80,
                "width {width}"
            );
        }
    }

    #[test]
    fn coloured_overview_styles_titles_terms_and_footer() {
        let text = overview(&command(), COLOUR, 80);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "\x1b[1mUsage:\x1b[22m db-mcp [options] [command]");
        assert!(lines.contains(&"  \x1b[36m-V, --version\x1b[39m   output the version number"));
        assert!(lines.contains(
            &"  \x1b[36madd [name]        \x1b[39m  Store a new connection's DSN under db-mcp/<name>"
        ));
        assert!(lines.contains(
            &"  \x1b[36mDB_DRIVER\x1b[39m                   postgres | sqlserver | oracle — required"
        ));
        assert!(text.ends_with(
            "\n\n\x1b[2mdb-mcp <command> --help shows one command's options. Typed in a terminal with\x1b[22m\n\
             \x1b[2mno arguments, db-mcp prints this screen; launched by an MCP client (stdin is a\x1b[22m\n\
             \x1b[2mpipe) it serves MCP over stdio. 'db-mcp serve' forces server mode by hand.\x1b[22m\n"
        ));
    }

    // Expected values were read from commander 15's Help#boxWrap.

    #[test]
    fn box_wrap_keeps_empty_and_blank_lines_empty() {
        assert_eq!(box_wrap("", 40), "");
        assert_eq!(box_wrap("a\n\nb", 40), "a\n\nb");
        assert_eq!(box_wrap("   ", 40), "");
        assert_eq!(box_wrap("a b   ", 40), "a b");
        assert_eq!(box_wrap("one two\r\nthree", 40), "one two\nthree");
        assert_eq!(box_wrap("a\rb", 40), "a\rb");
    }

    #[test]
    fn box_wrap_puts_a_word_longer_than_the_width_on_its_own_line() {
        let long = "x".repeat(50);
        assert_eq!(box_wrap(&format!("{long} y"), 40), format!("{long}\ny"));
        assert_eq!(
            box_wrap(&format!("y {long} z"), 40),
            format!("y\n{long}\nz")
        );
    }

    #[test]
    fn box_wrap_keeps_leading_whitespace_on_the_first_line_only() {
        let text = format!("  lead {}", "word ".repeat(10));
        assert_eq!(
            box_wrap(&text, 40),
            "  lead word word word word word word\nword word word word"
        );
        assert_eq!(box_wrap("first   second", 40), "first   second");
    }

    #[test]
    fn box_wrap_wraps_at_the_width_and_not_below_40() {
        let text = format!("{}b", "aaaa ".repeat(9));
        assert_eq!(box_wrap(&text, 39), text);
        assert_eq!(
            box_wrap(&text, 40),
            "aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa\naaaa b"
        );
    }

    #[test]
    fn box_wrap_splits_on_javascript_whitespace_and_counts_utf16() {
        let z = "z".repeat(40);
        assert_eq!(box_wrap(&format!("w\u{feff}{z}"), 40), format!("w\n{z}"));
        assert_eq!(box_wrap(&format!("w\u{85}{z}"), 40), format!("w\u{85}{z}"));
        let faces = |n| "😀".repeat(n);
        assert_eq!(
            box_wrap(&format!("{} a", faces(20)), 40),
            format!("{}\na", faces(20))
        );
        assert_eq!(
            box_wrap(&format!("{} a", faces(19)), 40),
            format!("{} a", faces(19))
        );
    }
}
