//! Shortest declared foreign-key join path finder for the cross-engine
//! `find_relationships` MCP tool.
//!
//! Takes a bounded [`QueryResult`] of visible declared foreign-key column rows
//! produced by any database adapter (PostgreSQL, SQL Server, or Oracle) and
//! finds a useful, deterministic shortest bidirectional join path between two
//! tables within `max_depth` (`1..=6`) hops.
//!
//! Each input row must be a JSON object with string fields `constraint_name`,
//! `from_schema`, `from_table`, `column_name`, `ref_schema`, `ref_table`, and
//! `ref_column` (or their uppercase equivalents on Oracle). Rows belonging to
//! the same foreign-key constraint are grouped in order to support composite
//! keys as a single hop.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::db::QueryResult;

/// Minimum allowed traversal depth.
pub const MIN_DEPTH: usize = 1;

/// Maximum allowed traversal depth.
pub const MAX_DEPTH: usize = 6;

/// Maximum number of ambiguity candidates printed in an error message before
/// summarizing the remainder.
const MAX_DISPLAY_CANDIDATES: usize = 10;

fn is_ws(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn trim_ws(s: &str) -> &str {
    s.trim_matches(is_ws)
}

/// Typed errors returned by [`find`] (wrapped in [`anyhow::Error`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationshipError {
    /// A required table argument was empty or blank.
    MissingTable { param: &'static str },
    /// `max_depth` was outside `MIN_DEPTH..=MAX_DEPTH`.
    InvalidMaxDepth {
        max_depth: usize,
        min: usize,
        max: usize,
    },
    /// A table or schema argument could not be parsed as a SQL identifier.
    InvalidIdentifier {
        param: &'static str,
        value: String,
        reason: String,
    },
    /// A schema-qualified table argument named a different schema than the
    /// accompanying `from_schema` or `to_schema` argument.
    ConflictingSchema {
        table_param: &'static str,
        schema_param: &'static str,
        table_schema: String,
        explicit_schema: String,
    },
    /// An edge row in `QueryResult::rows` was not an object or lacked a valid
    /// string for one of the required foreign-key fields.
    InvalidEdgeRow { row_index: usize, detail: String },
    /// `from_table` and `to_table` named or resolved to the same table.
    SameTable { table: String },
    /// A table argument matched multiple tables in the visible foreign-key
    /// graph and must be disambiguated.
    AmbiguousTable {
        param: &'static str,
        schema_param: &'static str,
        input: String,
        candidates: Vec<String>,
    },
}

impl fmt::Display for RelationshipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RelationshipError::MissingTable { param } => write!(f, "{param} is required"),
            RelationshipError::InvalidMaxDepth {
                max_depth,
                min,
                max,
            } => write!(
                f,
                "max_depth must be between {min} and {max} (got {max_depth})"
            ),
            RelationshipError::InvalidIdentifier {
                param,
                value,
                reason,
            } => write!(f, "invalid {param} \"{value}\": {reason}"),
            RelationshipError::ConflictingSchema {
                table_param,
                schema_param,
                table_schema,
                explicit_schema,
            } => write!(
                f,
                "conflicting schema in {table_param} (\"{table_schema}\") and {schema_param} (\"{explicit_schema}\")"
            ),
            RelationshipError::InvalidEdgeRow { row_index, detail } => {
                write!(f, "invalid foreign-key edge at row {row_index}: {detail}")
            }
            RelationshipError::SameTable { table } => {
                write!(
                    f,
                    "from_table and to_table refer to the same table \"{table}\""
                )
            }
            RelationshipError::AmbiguousTable {
                param,
                schema_param,
                input,
                candidates,
            } => {
                let shown: Vec<&str> = candidates
                    .iter()
                    .take(MAX_DISPLAY_CANDIDATES)
                    .map(String::as_str)
                    .collect();
                let extra = candidates.len().saturating_sub(shown.len());
                write!(
                    f,
                    "ambiguous {param} \"{input}\": matches {}",
                    shown.join(", ")
                )?;
                if extra > 0 {
                    write!(f, " (+{extra} more)")?;
                }
                write!(f, "; specify {schema_param}, schema.table, or exact casing")
            }
        }
    }
}

impl Error for RelationshipError {}

/// A table endpoint reported in [`RelationshipResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub qualified: String,
}

/// Direction a declared foreign-key constraint is traversed along a join step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// From referencing (child) table to referenced (parent) table.
    Forward,
    /// From referenced (parent) table to referencing (child) table.
    Reverse,
}

/// One aligned join column pair: `from_table.from_column = to_table.to_column`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ColumnPair {
    pub from_column: String,
    pub to_column: String,
}

/// One declared foreign-key hop along the returned join path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelationshipStep {
    pub from_schema: String,
    pub from_table: String,
    pub to_schema: String,
    pub to_table: String,
    pub direction: Direction,
    pub constraint_name: String,
    pub columns: Vec<ColumnPair>,
    pub on: String,
}

/// Structured JSON payload returned by [`find`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelationshipResult {
    pub found: bool,
    pub from: TableRef,
    pub to: TableRef,
    pub max_depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hop_count: Option<usize>,
    pub path: Vec<RelationshipStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join_sql: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternative_shortest_paths: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Finds a useful shortest bidirectional declared foreign-key join path between
/// two tables from a bounded adapter [`QueryResult`].
pub fn find(
    edges: QueryResult,
    from_table: &str,
    to_table: &str,
    from_schema: &str,
    to_schema: &str,
    max_depth: usize,
) -> Result<Value> {
    let result = find_relationships(
        edges,
        from_table,
        to_table,
        from_schema,
        to_schema,
        max_depth,
    )?;
    Ok(serde_json::to_value(result)?)
}

fn find_relationships(
    edges: QueryResult,
    from_table: &str,
    to_table: &str,
    from_schema: &str,
    to_schema: &str,
    max_depth: usize,
) -> std::result::Result<RelationshipResult, RelationshipError> {
    if !(MIN_DEPTH..=MAX_DEPTH).contains(&max_depth) {
        return Err(RelationshipError::InvalidMaxDepth {
            max_depth,
            min: MIN_DEPTH,
            max: MAX_DEPTH,
        });
    }

    let trimmed_from = trim_ws(from_table);
    if trimmed_from.is_empty() {
        return Err(RelationshipError::MissingTable {
            param: "from_table",
        });
    }
    let trimmed_to = trim_ws(to_table);
    if trimmed_to.is_empty() {
        return Err(RelationshipError::MissingTable { param: "to_table" });
    }

    let truncated_reason = edges
        .truncated_reason
        .as_deref()
        .map(trim_ws)
        .filter(|r| !r.is_empty())
        .map(str::to_owned);
    let is_truncated = edges.truncated == Some(true) || truncated_reason.is_some();

    let graph = parse_graph(&edges.rows)?;

    let from_query = parse_table_query(
        &graph,
        trimmed_from,
        from_schema,
        "from_table",
        "from_schema",
    )?;
    let to_query = parse_table_query(&graph, trimmed_to, to_schema, "to_table", "to_schema")?;

    if from_query.same_exact(&to_query) {
        return Err(RelationshipError::SameTable {
            table: from_query.display_qualified(),
        });
    }

    let from_res = resolve_table(&graph, &from_query, "from_table", "from_schema")?;
    let to_res = resolve_table(&graph, &to_query, "to_table", "to_schema")?;

    if let (Some(from_idx), Some(to_idx)) = (from_res, to_res)
        && from_idx == to_idx
    {
        return Err(RelationshipError::SameTable {
            table: format_qualified(&graph.nodes[from_idx]),
        });
    }

    let from_ref = table_ref_for(&graph, from_res, &from_query);
    let to_ref = table_ref_for(&graph, to_res, &to_query);

    let (Some(start), Some(target)) = (from_res, to_res) else {
        let note = missing_node_note(
            edges.rows.is_empty(),
            is_truncated,
            from_res.is_none().then_some(from_ref.qualified.as_str()),
            to_res.is_none().then_some(to_ref.qualified.as_str()),
        );
        return Ok(not_found_result(
            from_ref,
            to_ref,
            max_depth,
            is_truncated,
            truncated_reason,
            note,
        ));
    };

    let Some(found) = shortest_path(&graph, start, target, max_depth) else {
        let hops = hop_word(max_depth);
        let note = if is_truncated {
            format!(
                "No declared foreign-key path found between {} and {} within {max_depth} {hops} in the loaded foreign-key edges.",
                from_ref.qualified, to_ref.qualified
            )
        } else {
            format!(
                "No declared foreign-key path found between {} and {} within {max_depth} {hops}.",
                from_ref.qualified, to_ref.qualified
            )
        };
        return Ok(not_found_result(
            from_ref,
            to_ref,
            max_depth,
            is_truncated,
            truncated_reason,
            note,
        ));
    };

    let steps = build_steps(&graph, &found.steps);
    let join_sql = format_join_sql(&from_ref.qualified, &steps);
    let warning = is_truncated.then(|| truncation_warning(true, truncated_reason.as_deref()));

    Ok(RelationshipResult {
        found: true,
        from: from_ref,
        to: to_ref,
        max_depth,
        hop_count: Some(steps.len()),
        path: steps,
        join_sql: Some(join_sql),
        alternative_shortest_paths: (found.total_shortest_paths > 1)
            .then_some(found.total_shortest_paths - 1),
        truncated: is_truncated.then_some(true),
        truncated_reason: is_truncated.then_some(truncated_reason).flatten(),
        warning,
        note: None,
    })
}

fn not_found_result(
    from: TableRef,
    to: TableRef,
    max_depth: usize,
    is_truncated: bool,
    truncated_reason: Option<String>,
    note: String,
) -> RelationshipResult {
    let warning = is_truncated.then(|| truncation_warning(false, truncated_reason.as_deref()));
    RelationshipResult {
        found: false,
        from,
        to,
        max_depth,
        hop_count: None,
        path: Vec::new(),
        join_sql: None,
        alternative_shortest_paths: None,
        truncated: is_truncated.then_some(true),
        truncated_reason: is_truncated.then_some(truncated_reason).flatten(),
        warning,
        note: Some(note),
    }
}

fn truncation_warning(found: bool, reason: Option<&str>) -> String {
    let prefix = match reason {
        Some(reason) => format!("Foreign-key graph was truncated ({reason})"),
        None => "Foreign-key graph was truncated".to_owned(),
    };
    if found {
        format!(
            "{prefix}; this is the shortest path in the loaded edges, but a shorter path, an alternative path, or additional composite-key columns may have been omitted."
        )
    } else {
        format!(
            "{prefix}; no path was found in the loaded edges, but a relationship may exist in omitted foreign-key rows."
        )
    }
}

fn missing_node_note(
    empty_edges: bool,
    is_truncated: bool,
    missing_from: Option<&str>,
    missing_to: Option<&str>,
) -> String {
    if empty_edges {
        return if is_truncated {
            "No foreign-key edges were loaded before truncation.".to_owned()
        } else {
            "No visible declared foreign keys were returned for this database; tables may have no declared foreign keys or lack visibility.".to_owned()
        };
    }

    let missing_desc = match (missing_from, missing_to) {
        (Some(a), Some(b)) => format!("neither \"{a}\" nor \"{b}\""),
        (Some(a), None) => format!("\"{a}\""),
        (None, Some(b)) => format!("\"{b}\""),
        (None, None) => unreachable!("called only when at least one endpoint is unresolved"),
    };

    if is_truncated {
        match (missing_from, missing_to) {
            (Some(a), Some(b)) => format!(
                "Neither \"{a}\" nor \"{b}\" appeared in the truncated foreign-key edge set; their foreign keys may have been omitted."
            ),
            _ => format!(
                "{missing_desc} did not appear in the truncated foreign-key edge set; its foreign keys may have been omitted."
            ),
        }
    } else {
        match (missing_from, missing_to) {
            (Some(_), Some(_)) => format!(
                "No visible declared foreign keys involve {missing_desc}; the tables may have no declared foreign keys, may be in another schema, or may not exist (try list_tables or search_schema)."
            ),
            _ => format!(
                "No visible declared foreign keys involve {missing_desc}; the table may have no declared foreign keys, may be in another schema, or may not exist (try list_tables or search_schema)."
            ),
        }
    }
}

fn hop_word(n: usize) -> &'static str {
    if n == 1 { "hop" } else { "hops" }
}

// --- identifier parsing & formatting ----------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    None,
    /// Double-quoted SQL identifier (`"Name"`): opts into exact-case matching.
    Double,
    /// SQL Server bracket-quoted identifier (`[Name]`): allows CI fallback.
    Bracket,
}

impl QuoteKind {
    fn allows_ci(self) -> bool {
        !matches!(self, QuoteKind::Double)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ident {
    value: String,
    quote: QuoteKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableQuery {
    schema: Option<Ident>,
    table: Ident,
}

impl TableQuery {
    fn same_exact(&self, other: &Self) -> bool {
        self.schema.as_ref().map(|s| s.value.as_str())
            == other.schema.as_ref().map(|s| s.value.as_str())
            && self.table.value == other.table.value
    }

    fn display_qualified(&self) -> String {
        match &self.schema {
            Some(schema) => format!(
                "{}.{}",
                format_ident(&schema.value),
                format_ident(&self.table.value)
            ),
            None => format_ident(&self.table.value),
        }
    }
}

fn parse_table_query(
    graph: &Graph,
    trimmed_table: &str,
    raw_schema: &str,
    table_param: &'static str,
    schema_param: &'static str,
) -> std::result::Result<TableQuery, RelationshipError> {
    let trimmed_schema = trim_ws(raw_schema);
    let explicit_schema = if trimmed_schema.is_empty() {
        None
    } else {
        Some(parse_single_schema(trimmed_schema, schema_param)?)
    };

    // If an explicit schema was given and the table name has unquoted dots
    // (e.g. a table literally named `v1.users` from `list_tables`), honor an
    // exact or case-insensitive literal match in that schema before splitting.
    if let Some(ref schema) = explicit_schema
        && trimmed_table.contains('.')
        && !trimmed_table.contains(['"', '[', ']'])
    {
        let literal = TableQuery {
            schema: Some(schema.clone()),
            table: Ident {
                value: trimmed_table.to_owned(),
                quote: QuoteKind::None,
            },
        };
        if has_graph_match(graph, &literal) {
            return Ok(literal);
        }
    }

    let (embedded_schema, table) = parse_qualified_table(trimmed_table, table_param)?;

    let schema = match (embedded_schema, explicit_schema) {
        (Some(a), Some(b)) => {
            if a.value != b.value {
                return Err(RelationshipError::ConflictingSchema {
                    table_param,
                    schema_param,
                    table_schema: a.value,
                    explicit_schema: b.value,
                });
            }
            let quote = if matches!(a.quote, QuoteKind::Double)
                || matches!(b.quote, QuoteKind::Double)
            {
                QuoteKind::Double
            } else if matches!(a.quote, QuoteKind::Bracket) || matches!(b.quote, QuoteKind::Bracket)
            {
                QuoteKind::Bracket
            } else {
                QuoteKind::None
            };
            Some(Ident {
                value: a.value,
                quote,
            })
        }
        (Some(s), None) | (None, Some(s)) => Some(s),
        (None, None) => None,
    };

    Ok(TableQuery { schema, table })
}

fn has_graph_match(graph: &Graph, query: &TableQuery) -> bool {
    let Some(schema) = &query.schema else {
        return false;
    };
    graph.nodes.iter().any(|node| {
        let schema_ok = if schema.quote.allows_ci() {
            ci_eq(&node.schema, &schema.value)
        } else {
            node.schema == schema.value
        };
        schema_ok && ci_eq(&node.table, &query.table.value)
    })
}

/// Parses `table` or `schema.table`, supporting `"..."` (escaped `""`) and
/// `[...]` (escaped `]]`) delimiters so identifiers containing dots, spaces,
/// or quotes stay intact.
fn parse_qualified_table(
    input: &str,
    param: &'static str,
) -> std::result::Result<(Option<Ident>, Ident), RelationshipError> {
    let invalid = |reason: &str| RelationshipError::InvalidIdentifier {
        param,
        value: input.to_owned(),
        reason: reason.to_owned(),
    };

    let mut parts: Vec<Ident> = Vec::with_capacity(2);
    let mut rest = input;

    loop {
        rest = rest.trim_start_matches(is_ws);
        if rest.is_empty() {
            return Err(invalid("empty identifier segment"));
        }

        let (ident, after) = scan_ident_segment(rest, true).map_err(invalid)?;
        parts.push(ident);

        let after = after.trim_start_matches(is_ws);
        if after.is_empty() {
            break;
        }
        if let Some(next) = after.strip_prefix('.') {
            if trim_ws(next).is_empty() {
                return Err(invalid("empty table name after '.'"));
            }
            rest = next;
        } else {
            return Err(invalid("unexpected characters after identifier"));
        }
    }

    match parts.len() {
        1 => Ok((None, parts.remove(0))),
        2 => {
            let table = parts.pop().expect("two parts");
            let schema = parts.pop().expect("two parts");
            Ok((Some(schema), table))
        }
        _ => Err(invalid("expected 'table' or 'schema.table'")),
    }
}

/// Parses a standalone schema/owner parameter. Quoted forms (`"..."` or `[...]`)
/// are unescaped; unquoted values are taken verbatim (allowing literal dots in
/// schema names when passed via `from_schema`/`to_schema`).
fn parse_single_schema(
    input: &str,
    param: &'static str,
) -> std::result::Result<Ident, RelationshipError> {
    let invalid = |reason: &str| RelationshipError::InvalidIdentifier {
        param,
        value: input.to_owned(),
        reason: reason.to_owned(),
    };

    let (ident, after) = scan_ident_segment(input, false).map_err(invalid)?;
    if !trim_ws(after).is_empty() {
        return Err(invalid("unexpected characters after schema identifier"));
    }
    Ok(ident)
}

fn scan_ident_segment(
    input: &str,
    stop_at_dot: bool,
) -> std::result::Result<(Ident, &str), &'static str> {
    let mut chars = input.char_indices().peekable();
    match chars.peek().map(|&(_, c)| c) {
        Some('"') => {
            chars.next();
            let mut value = String::new();
            while let Some((idx, ch)) = chars.next() {
                if ch == '"' {
                    if let Some(&(_, '"')) = chars.peek() {
                        chars.next();
                        value.push('"');
                    } else {
                        if trim_ws(&value).is_empty() {
                            return Err("empty quoted identifier");
                        }
                        return Ok((
                            Ident {
                                value,
                                quote: QuoteKind::Double,
                            },
                            &input[idx + 1..],
                        ));
                    }
                } else {
                    value.push(ch);
                }
            }
            Err("unclosed double quote")
        }
        Some('[') => {
            chars.next();
            let mut value = String::new();
            while let Some((idx, ch)) = chars.next() {
                if ch == ']' {
                    if let Some(&(_, ']')) = chars.peek() {
                        chars.next();
                        value.push(']');
                    } else {
                        if trim_ws(&value).is_empty() {
                            return Err("empty bracketed identifier");
                        }
                        return Ok((
                            Ident {
                                value,
                                quote: QuoteKind::Bracket,
                            },
                            &input[idx + 1..],
                        ));
                    }
                } else {
                    value.push(ch);
                }
            }
            Err("unclosed bracket")
        }
        Some('.') if stop_at_dot => Err("empty identifier before '.'"),
        Some(']') => Err("unexpected ']' in identifier"),
        Some(_) => {
            let mut end = input.len();
            for (idx, ch) in chars {
                if stop_at_dot && ch == '.' {
                    end = idx;
                    break;
                }
                if matches!(ch, '"' | '[' | ']') {
                    return Err("unexpected quote or bracket in unquoted identifier");
                }
            }
            let raw = trim_ws(&input[..end]);
            if raw.is_empty() {
                return Err("empty identifier segment");
            }
            Ok((
                Ident {
                    value: raw.to_owned(),
                    quote: QuoteKind::None,
                },
                &input[end..],
            ))
        }
        None => Err("empty identifier"),
    }
}

fn format_ident(ident: &str) -> String {
    let simple = !ident.is_empty()
        && !ident.as_bytes()[0].is_ascii_digit()
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if simple {
        ident.to_owned()
    } else {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

fn format_qualified(id: &TableId) -> String {
    format!("{}.{}", format_ident(&id.schema), format_ident(&id.table))
}

fn format_on(from: &TableId, to: &TableId, columns: &[ColumnPair]) -> String {
    let left = format_qualified(from);
    let right = format_qualified(to);
    columns
        .iter()
        .map(|pair| {
            format!(
                "{left}.{} = {right}.{}",
                format_ident(&pair.from_column),
                format_ident(&pair.to_column)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn format_join_sql(start_qualified: &str, steps: &[RelationshipStep]) -> String {
    let mut sql = format!("FROM {start_qualified}");
    for step in steps {
        let target = format!(
            "{}.{}",
            format_ident(&step.to_schema),
            format_ident(&step.to_table)
        );
        sql.push_str(&format!(" JOIN {target} ON {}", step.on));
    }
    sql
}

// --- graph building & table disambiguation ----------------------------------

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TableId {
    schema: String,
    table: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ConstraintKey {
    from_schema: String,
    from_table: String,
    constraint_name: String,
    ref_schema: String,
    ref_table: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectedEdge {
    to: usize,
    direction: Direction,
    constraint_name: String,
    columns: Vec<ColumnPair>,
}

struct Graph {
    /// Sorted unique tables present in the visible FK rows.
    nodes: Vec<TableId>,
    /// Distinct non-self adjacent tables per node (hub penalty tie-breaker).
    degree: Vec<usize>,
    /// Deterministic sorted adjacency list per node.
    adj: Vec<Vec<DirectedEdge>>,
}

fn row_required_str<'a>(
    map: &'a Map<String, Value>,
    lower: &str,
    upper: &str,
    row_index: usize,
) -> std::result::Result<&'a str, RelationshipError> {
    let value = map
        .get(lower)
        .or_else(|| map.get(upper))
        .or_else(|| {
            map.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(lower))
                .map(|(_, v)| v)
        })
        .ok_or_else(|| RelationshipError::InvalidEdgeRow {
            row_index,
            detail: format!("missing required field \"{lower}\""),
        })?;

    let text = value
        .as_str()
        .ok_or_else(|| RelationshipError::InvalidEdgeRow {
            row_index,
            detail: format!("field \"{lower}\" must be a string"),
        })?;

    if trim_ws(text).is_empty() {
        return Err(RelationshipError::InvalidEdgeRow {
            row_index,
            detail: format!("field \"{lower}\" must not be blank"),
        });
    }
    Ok(text)
}

fn parse_graph(rows: &[Value]) -> std::result::Result<Graph, RelationshipError> {
    let mut node_set: BTreeSet<TableId> = BTreeSet::new();
    let mut grouped: BTreeMap<ConstraintKey, Vec<ColumnPair>> = BTreeMap::new();

    for (row_index, row) in rows.iter().enumerate() {
        let map = row
            .as_object()
            .ok_or_else(|| RelationshipError::InvalidEdgeRow {
                row_index,
                detail: "row must be a JSON object".to_owned(),
            })?;

        let constraint_name =
            row_required_str(map, "constraint_name", "CONSTRAINT_NAME", row_index)?;
        let from_schema = row_required_str(map, "from_schema", "FROM_SCHEMA", row_index)?;
        let from_table = row_required_str(map, "from_table", "FROM_TABLE", row_index)?;
        let column_name = row_required_str(map, "column_name", "COLUMN_NAME", row_index)?;
        let ref_schema = row_required_str(map, "ref_schema", "REF_SCHEMA", row_index)?;
        let ref_table = row_required_str(map, "ref_table", "REF_TABLE", row_index)?;
        let ref_column = row_required_str(map, "ref_column", "REF_COLUMN", row_index)?;

        node_set.insert(TableId {
            schema: from_schema.to_owned(),
            table: from_table.to_owned(),
        });
        node_set.insert(TableId {
            schema: ref_schema.to_owned(),
            table: ref_table.to_owned(),
        });

        let key = ConstraintKey {
            from_schema: from_schema.to_owned(),
            from_table: from_table.to_owned(),
            constraint_name: constraint_name.to_owned(),
            ref_schema: ref_schema.to_owned(),
            ref_table: ref_table.to_owned(),
        };
        let pair = ColumnPair {
            from_column: column_name.to_owned(),
            to_column: ref_column.to_owned(),
        };
        let cols = grouped.entry(key).or_default();
        if !cols.contains(&pair) {
            cols.push(pair);
        }
    }

    let nodes: Vec<TableId> = node_set.into_iter().collect();
    let node_index: BTreeMap<&TableId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, id)| (id, idx))
        .collect();

    let n = nodes.len();
    let mut adj: Vec<Vec<DirectedEdge>> = vec![Vec::new(); n];
    let mut neighbors: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];

    for (key, cols) in grouped {
        let from_id = TableId {
            schema: key.from_schema,
            table: key.from_table,
        };
        let to_id = TableId {
            schema: key.ref_schema,
            table: key.ref_table,
        };
        let from_idx = node_index[&from_id];
        let to_idx = node_index[&to_id];

        // Self-referencing FKs still register the table as a known node above,
        // but cannot contribute to a shortest simple path between distinct tables.
        if from_idx == to_idx {
            continue;
        }

        neighbors[from_idx].insert(to_idx);
        neighbors[to_idx].insert(from_idx);

        let reverse_cols: Vec<ColumnPair> = cols
            .iter()
            .map(|pair| ColumnPair {
                from_column: pair.to_column.clone(),
                to_column: pair.from_column.clone(),
            })
            .collect();

        adj[from_idx].push(DirectedEdge {
            to: to_idx,
            direction: Direction::Forward,
            constraint_name: key.constraint_name.clone(),
            columns: cols,
        });
        adj[to_idx].push(DirectedEdge {
            to: from_idx,
            direction: Direction::Reverse,
            constraint_name: key.constraint_name,
            columns: reverse_cols,
        });
    }

    for edges in &mut adj {
        edges.sort_by(|a, b| {
            a.direction
                .cmp(&b.direction)
                .then_with(|| a.to.cmp(&b.to))
                .then_with(|| a.constraint_name.cmp(&b.constraint_name))
                .then_with(|| a.columns.cmp(&b.columns))
        });
    }

    let degree = neighbors.into_iter().map(|set| set.len()).collect();

    Ok(Graph { nodes, degree, adj })
}

fn ci_eq(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// Resolves a parsed table query against the graph's visible tables in three
/// precedence tiers:
/// 1. Exact match on all provided components (table, plus schema if given).
/// 2. Partial exact match (when schema is given): exact schema + CI table, or
///    CI schema + exact table (respecting double-quote exactness).
/// 3. Case-insensitive match on all unquoted / bracket-quoted components.
fn resolve_table(
    graph: &Graph,
    query: &TableQuery,
    param: &'static str,
    schema_param: &'static str,
) -> std::result::Result<Option<usize>, RelationshipError> {
    let pick = |matches: Vec<usize>| -> std::result::Result<Option<usize>, RelationshipError> {
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches[0])),
            _ => Err(RelationshipError::AmbiguousTable {
                param,
                schema_param,
                input: query.display_qualified(),
                candidates: matches
                    .into_iter()
                    .map(|idx| format_qualified(&graph.nodes[idx]))
                    .collect(),
            }),
        }
    };

    // Tier 1: exact match on every provided component.
    let exact: Vec<usize> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            node.table == query.table.value
                && query
                    .schema
                    .as_ref()
                    .is_none_or(|schema| node.schema == schema.value)
        })
        .map(|(idx, _)| idx)
        .collect();
    if !exact.is_empty() {
        return pick(exact);
    }

    // Tier 2: when a schema was provided, prefer matches where one component
    // matches with exact case and the other matches case-insensitively.
    if let Some(schema) = &query.schema {
        let partial: Vec<usize> = graph
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                let exact_schema_ci_table = node.schema == schema.value
                    && query.table.quote.allows_ci()
                    && ci_eq(&node.table, &query.table.value);
                let ci_schema_exact_table = schema.quote.allows_ci()
                    && ci_eq(&node.schema, &schema.value)
                    && node.table == query.table.value;
                exact_schema_ci_table || ci_schema_exact_table
            })
            .map(|(idx, _)| idx)
            .collect();
        if !partial.is_empty() {
            return pick(partial);
        }
    }

    // Tier 3: case-insensitive fallback for non-double-quoted components.
    let folded: Vec<usize> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            let table_ok = if query.table.quote.allows_ci() {
                ci_eq(&node.table, &query.table.value)
            } else {
                node.table == query.table.value
            };
            let schema_ok = match &query.schema {
                None => true,
                Some(schema) if schema.quote.allows_ci() => ci_eq(&node.schema, &schema.value),
                Some(schema) => node.schema == schema.value,
            };
            table_ok && schema_ok
        })
        .map(|(idx, _)| idx)
        .collect();
    pick(folded)
}

fn table_ref_for(graph: &Graph, resolved: Option<usize>, query: &TableQuery) -> TableRef {
    match resolved {
        Some(idx) => {
            let id = &graph.nodes[idx];
            TableRef {
                schema: Some(id.schema.clone()),
                table: id.table.clone(),
                qualified: format_qualified(id),
            }
        }
        None => TableRef {
            schema: query.schema.as_ref().map(|s| s.value.clone()),
            table: query.table.value.clone(),
            qualified: query.display_qualified(),
        },
    }
}

// --- bounded shortest-path search & useful-path ranking ---------------------

#[derive(Clone)]
struct PathState {
    /// Count of `Forward -> Reverse` shared-parent fan-out peaks along the path.
    peaks: usize,
    /// Sum of distinct-neighbor degrees of intermediate tables (avoids hubs).
    sum_mid_degree: usize,
    /// Number of hops crossing between different schemas.
    cross_schema_hops: usize,
    /// `(from_node, edge_index_in_adj)` for each hop (length <= MAX_DEPTH).
    steps: Vec<(usize, usize)>,
}

impl PathState {
    fn rank_key(&self) -> (usize, usize, usize, &[(usize, usize)]) {
        (
            self.peaks,
            self.sum_mid_degree,
            self.cross_schema_hops,
            &self.steps,
        )
    }
}

struct FoundPath {
    steps: Vec<(usize, usize)>,
    total_shortest_paths: usize,
}

fn dir_slot(dir: Direction) -> usize {
    match dir {
        Direction::Forward => 0,
        Direction::Reverse => 1,
    }
}

/// Finds the optimal shortest path within `max_depth` hops in O(V + E) time
/// using bounded BFS followed by layered dynamic programming on the
/// shortest-path DAG. Every path in the shortest-path DAG is guaranteed simple
/// (no repeated nodes) and strictly bounded to `<= max_depth` hops.
fn shortest_path(
    graph: &Graph,
    start: usize,
    target: usize,
    max_depth: usize,
) -> Option<FoundPath> {
    let n = graph.nodes.len();
    let mut dist: Vec<Option<usize>> = vec![None; n];
    let mut queue = VecDeque::new();
    dist[start] = Some(0);
    queue.push_back(start);

    while let Some(u) = queue.pop_front() {
        let d = dist[u].unwrap_or(usize::MAX);
        if d >= max_depth || dist[target].is_some_and(|td| d >= td) {
            continue;
        }
        for edge in &graph.adj[u] {
            if dist[edge.to].is_none() {
                dist[edge.to] = Some(d + 1);
                queue.push_back(edge.to);
            }
        }
    }

    let shortest_len = dist[target]?;

    // Partition nodes by BFS distance for layers 0..shortest_len.
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); shortest_len];
    for (idx, d) in dist.iter().enumerate() {
        if let Some(layer) = *d
            && layer < shortest_len
        {
            layers[layer].push(idx);
        }
    }

    // Count all shortest paths in the shortest-path DAG (saturating).
    let mut path_counts: Vec<usize> = vec![0; n];
    path_counts[start] = 1;
    for (layer, nodes_in_layer) in layers.iter().enumerate() {
        let next_layer = layer + 1;
        for &u in nodes_in_layer {
            let ways = path_counts[u];
            if ways == 0 {
                continue;
            }
            for edge in &graph.adj[u] {
                if dist[edge.to] == Some(next_layer)
                    && (next_layer < shortest_len || edge.to == target)
                {
                    path_counts[edge.to] = path_counts[edge.to].saturating_add(ways);
                }
            }
        }
    }

    // Layered DP over (node, last_direction) to pick the most useful shortest path:
    // 1. Minimum hop count (enforced by shortest-path DAG)
    // 2. Minimum (Forward -> Reverse) shared-parent fan-out peaks
    // 3. Minimum sum of intermediate node degrees (avoids high-degree hub tables)
    // 4. Minimum cross-schema hops
    // 5. Deterministic lexicographic order over sorted edges
    let mut cur_states: BTreeMap<usize, [Option<PathState>; 2]> = BTreeMap::new();
    let initial = PathState {
        peaks: 0,
        sum_mid_degree: 0,
        cross_schema_hops: 0,
        steps: Vec::with_capacity(shortest_len),
    };
    cur_states.insert(start, [Some(initial), None]);

    for layer in 0..shortest_len {
        let next_layer = layer + 1;
        let mut next_states: BTreeMap<usize, [Option<PathState>; 2]> = BTreeMap::new();

        for (&u, slots) in &cur_states {
            let iter_slots: [(Option<Direction>, Option<&PathState>); 2] = if layer == 0 {
                [(None, slots[0].as_ref()), (None, None)]
            } else {
                [
                    (Some(Direction::Forward), slots[0].as_ref()),
                    (Some(Direction::Reverse), slots[1].as_ref()),
                ]
            };

            for (prev_dir, maybe_state) in iter_slots {
                let Some(prev) = maybe_state else {
                    continue;
                };
                for (edge_idx, edge) in graph.adj[u].iter().enumerate() {
                    if dist[edge.to] != Some(next_layer) {
                        continue;
                    }
                    if next_layer == shortest_len && edge.to != target {
                        continue;
                    }

                    let add_peak = usize::from(
                        prev_dir == Some(Direction::Forward)
                            && edge.direction == Direction::Reverse,
                    );
                    let add_mid_degree = if next_layer < shortest_len {
                        graph.degree[edge.to]
                    } else {
                        0
                    };
                    let add_cross =
                        usize::from(graph.nodes[u].schema != graph.nodes[edge.to].schema);

                    let mut steps = prev.steps.clone();
                    steps.push((u, edge_idx));
                    let candidate = PathState {
                        peaks: prev.peaks + add_peak,
                        sum_mid_degree: prev.sum_mid_degree.saturating_add(add_mid_degree),
                        cross_schema_hops: prev.cross_schema_hops + add_cross,
                        steps,
                    };

                    let slot = dir_slot(edge.direction);
                    let entry = next_states.entry(edge.to).or_insert([None, None]);
                    let replace = match &entry[slot] {
                        None => true,
                        Some(existing) => candidate.rank_key() < existing.rank_key(),
                    };
                    if replace {
                        entry[slot] = Some(candidate);
                    }
                }
            }
        }

        cur_states = next_states;
    }

    let target_slots = cur_states.remove(&target)?;
    let best = target_slots
        .into_iter()
        .flatten()
        .min_by(|a, b| a.rank_key().cmp(&b.rank_key()))?;

    Some(FoundPath {
        steps: best.steps,
        total_shortest_paths: path_counts[target],
    })
}

fn build_steps(graph: &Graph, steps: &[(usize, usize)]) -> Vec<RelationshipStep> {
    steps
        .iter()
        .map(|&(u, edge_idx)| {
            let edge = &graph.adj[u][edge_idx];
            let from = &graph.nodes[u];
            let to = &graph.nodes[edge.to];
            let on = format_on(from, to, &edge.columns);
            RelationshipStep {
                from_schema: from.schema.clone(),
                from_table: from.table.clone(),
                to_schema: to.schema.clone(),
                to_table: to.table.clone(),
                direction: edge.direction,
                constraint_name: edge.constraint_name.clone(),
                columns: edge.columns.clone(),
                on,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fk_row(
        constraint: &str,
        from_schema: &str,
        from_table: &str,
        column: &str,
        ref_schema: &str,
        ref_table: &str,
        ref_column: &str,
    ) -> Value {
        json!({
            "constraint_name": constraint,
            "from_schema": from_schema,
            "from_table": from_table,
            "column_name": column,
            "ref_schema": ref_schema,
            "ref_table": ref_table,
            "ref_column": ref_column,
        })
    }

    fn oracle_fk_row(
        constraint: &str,
        from_schema: &str,
        from_table: &str,
        column: &str,
        ref_schema: &str,
        ref_table: &str,
        ref_column: &str,
    ) -> Value {
        json!({
            "CONSTRAINT_NAME": constraint,
            "FROM_SCHEMA": from_schema,
            "FROM_TABLE": from_table,
            "COLUMN_NAME": column,
            "REF_SCHEMA": ref_schema,
            "REF_TABLE": ref_table,
            "REF_COLUMN": ref_column,
        })
    }

    fn qr(rows: Vec<Value>) -> QueryResult {
        let row_count = rows.len();
        QueryResult {
            columns: Some(vec![
                "constraint_name".to_owned(),
                "from_schema".to_owned(),
                "from_table".to_owned(),
                "column_name".to_owned(),
                "ref_schema".to_owned(),
                "ref_table".to_owned(),
                "ref_column".to_owned(),
            ]),
            rows,
            row_count,
            truncated: None,
            truncated_reason: None,
            rows_affected: None,
        }
    }

    fn truncated_qr(rows: Vec<Value>, reason: Option<&str>) -> QueryResult {
        let mut result = qr(rows);
        result.truncated = Some(true);
        result.truncated_reason = reason.map(str::to_owned);
        result
    }

    fn downcast(err: &anyhow::Error) -> &RelationshipError {
        err.downcast_ref::<RelationshipError>()
            .unwrap_or_else(|| panic!("expected RelationshipError, got: {err:?}"))
    }

    #[test]
    fn direct_forward_and_reverse_foreign_keys() {
        let edges = qr(vec![fk_row(
            "gadgets_widget_id_fkey",
            "public",
            "gadgets",
            "widget_id",
            "public",
            "widgets",
            "id",
        )]);

        let forward = find(edges.clone(), "gadgets", "widgets", "", "", 3).unwrap();
        assert_eq!(
            forward,
            json!({
                "found": true,
                "from": {
                    "schema": "public",
                    "table": "gadgets",
                    "qualified": "public.gadgets"
                },
                "to": {
                    "schema": "public",
                    "table": "widgets",
                    "qualified": "public.widgets"
                },
                "max_depth": 3,
                "hop_count": 1,
                "path": [
                    {
                        "from_schema": "public",
                        "from_table": "gadgets",
                        "to_schema": "public",
                        "to_table": "widgets",
                        "direction": "forward",
                        "constraint_name": "gadgets_widget_id_fkey",
                        "columns": [
                            {
                                "from_column": "widget_id",
                                "to_column": "id"
                            }
                        ],
                        "on": "public.gadgets.widget_id = public.widgets.id"
                    }
                ],
                "join_sql": "FROM public.gadgets JOIN public.widgets ON public.gadgets.widget_id = public.widgets.id"
            })
        );

        let reverse = find(edges, "widgets", "gadgets", "", "", 3).unwrap();
        assert_eq!(reverse["found"], true);
        assert_eq!(reverse["hop_count"], 1);
        assert_eq!(reverse["path"][0]["direction"], "reverse");
        assert_eq!(
            reverse["path"][0]["columns"],
            json!([{ "from_column": "id", "to_column": "widget_id" }])
        );
        assert_eq!(
            reverse["path"][0]["on"],
            "public.widgets.id = public.gadgets.widget_id"
        );
        assert_eq!(
            reverse["join_sql"],
            "FROM public.widgets JOIN public.gadgets ON public.widgets.id = public.gadgets.widget_id"
        );
    }

    #[test]
    fn bidirectional_many_to_many_and_composite_keys_in_order() {
        // Interleaved composite FK rows plus a duplicate pair to verify grouping & dedup.
        let edges = qr(vec![
            fk_row(
                "fk_oi_order",
                "sales",
                "order_items",
                "tenant_id",
                "sales",
                "orders",
                "tenant_id",
            ),
            fk_row(
                "fk_oi_product",
                "sales",
                "order_items",
                "tenant_id",
                "catalog",
                "products",
                "tenant_id",
            ),
            fk_row(
                "fk_oi_order",
                "sales",
                "order_items",
                "order_id",
                "sales",
                "orders",
                "id",
            ),
            fk_row(
                "fk_oi_order",
                "sales",
                "order_items",
                "order_id",
                "sales",
                "orders",
                "id",
            ),
            fk_row(
                "fk_oi_product",
                "sales",
                "order_items",
                "product_id",
                "catalog",
                "products",
                "id",
            ),
        ]);

        let out = find(edges, "orders", "products", "sales", "catalog", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 2);
        assert_eq!(out["path"][0]["direction"], "reverse");
        assert_eq!(out["path"][0]["constraint_name"], "fk_oi_order");
        assert_eq!(
            out["path"][0]["columns"],
            json!([
                { "from_column": "tenant_id", "to_column": "tenant_id" },
                { "from_column": "id", "to_column": "order_id" }
            ])
        );
        assert_eq!(
            out["path"][0]["on"],
            "sales.orders.tenant_id = sales.order_items.tenant_id AND sales.orders.id = sales.order_items.order_id"
        );
        assert_eq!(out["path"][1]["direction"], "forward");
        assert_eq!(out["path"][1]["constraint_name"], "fk_oi_product");
        assert_eq!(
            out["path"][1]["columns"],
            json!([
                { "from_column": "tenant_id", "to_column": "tenant_id" },
                { "from_column": "product_id", "to_column": "id" }
            ])
        );
        assert_eq!(
            out["join_sql"],
            "FROM sales.orders \
             JOIN sales.order_items ON sales.orders.tenant_id = sales.order_items.tenant_id AND sales.orders.id = sales.order_items.order_id \
             JOIN catalog.products ON sales.order_items.tenant_id = catalog.products.tenant_id AND sales.order_items.product_id = catalog.products.id"
        );
    }

    #[test]
    fn oracle_uppercase_keys_and_values_preserve_catalog_case() {
        let edges = qr(vec![
            oracle_fk_row(
                "FK_GADGETS_WIDGET",
                "SMOKE",
                "GADGETS",
                "WIDGET_ID",
                "SMOKE",
                "WIDGETS",
                "ID",
            ),
            oracle_fk_row(
                "FK_PARTS_GADGET",
                "SMOKE",
                "PARTS",
                "GADGET_ID",
                "SMOKE",
                "GADGETS",
                "ID",
            ),
        ]);

        let out = find(edges, "widgets", "parts", "smoke", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["schema"], "SMOKE");
        assert_eq!(out["from"]["table"], "WIDGETS");
        assert_eq!(out["from"]["qualified"], "SMOKE.WIDGETS");
        assert_eq!(out["to"]["schema"], "SMOKE");
        assert_eq!(out["to"]["table"], "PARTS");
        assert_eq!(out["hop_count"], 2);
        assert_eq!(
            out["path"][0]["on"],
            "SMOKE.WIDGETS.ID = SMOKE.GADGETS.WIDGET_ID"
        );
        assert_eq!(
            out["path"][1]["on"],
            "SMOKE.GADGETS.ID = SMOKE.PARTS.GADGET_ID"
        );
    }

    #[test]
    fn preserves_mixed_case_and_quoted_special_identifiers() {
        let edges = qr(vec![fk_row(
            "FK_OrderItems_Sku",
            "My.Schema",
            "Order Items",
            "SKU.Code",
            "Catalog",
            "SKU\"Master",
            "Code",
        )]);

        let out = find(
            edges.clone(),
            "\"My.Schema\".\"Order Items\"",
            "\"SKU\"\"Master\"",
            "",
            "Catalog",
            3,
        )
        .unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["schema"], "My.Schema");
        assert_eq!(out["from"]["table"], "Order Items");
        assert_eq!(out["from"]["qualified"], "\"My.Schema\".\"Order Items\"");
        assert_eq!(out["to"]["schema"], "Catalog");
        assert_eq!(out["to"]["table"], "SKU\"Master");
        assert_eq!(out["to"]["qualified"], "Catalog.\"SKU\"\"Master\"");
        assert_eq!(
            out["path"][0]["on"],
            "\"My.Schema\".\"Order Items\".\"SKU.Code\" = Catalog.\"SKU\"\"Master\".Code"
        );

        // SQL Server bracket-quoted identifiers with CI fallback and escaped `]]`.
        let mssql_edges = qr(vec![fk_row(
            "FK_Line_Header",
            "dbo",
            "Order]Lines",
            "OrderId",
            "dbo",
            "Orders",
            "Id",
        )]);
        let out = find(mssql_edges, "[dbo].[order]]lines]", "[ORDERS]", "", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["table"], "Order]Lines");
        assert_eq!(out["to"]["table"], "Orders");
    }

    #[test]
    fn disambiguates_schemas_and_reports_ambiguity() {
        let edges = qr(vec![
            fk_row(
                "fk_customer",
                "sales",
                "orders",
                "customer_id",
                "sales",
                "customers",
                "id",
            ),
            fk_row(
                "fk_customer",
                "archive",
                "orders",
                "customer_id",
                "archive",
                "customers",
                "id",
            ),
            fk_row(
                "fk_archive_live",
                "archive",
                "orders",
                "live_order_id",
                "sales",
                "orders",
                "id",
            ),
        ]);

        // Unqualified `orders` is ambiguous across schemas.
        let err = find(edges.clone(), "orders", "sales.customers", "", "", 3).unwrap_err();
        assert_eq!(
            downcast(&err),
            &RelationshipError::AmbiguousTable {
                param: "from_table",
                schema_param: "from_schema",
                input: "orders".to_owned(),
                candidates: vec!["archive.orders".to_owned(), "sales.orders".to_owned()],
            }
        );
        assert!(err.to_string().contains("archive.orders, sales.orders"));

        // Disambiguating with schema parameter succeeds.
        let out = find(edges.clone(), "orders", "customers", "sales", "sales", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["qualified"], "sales.orders");
        assert_eq!(out["to"]["qualified"], "sales.customers");

        // Disambiguating with qualified `schema.table` succeeds.
        let out = find(edges.clone(), "sales.orders", "sales.customers", "", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 1);

        // Same table name in different schemas is NOT `SameTable` and resolves cleanly.
        let out = find(edges, "orders", "orders", "sales", "archive", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["qualified"], "sales.orders");
        assert_eq!(out["to"]["qualified"], "archive.orders");
        assert_eq!(out["path"][0]["constraint_name"], "fk_archive_live");
    }

    #[test]
    fn disambiguates_case_distinct_tables_and_respects_double_quotes() {
        let edges = qr(vec![
            fk_row(
                "fk_lower",
                "public",
                "orders",
                "cust_id",
                "public",
                "customers",
                "id",
            ),
            fk_row(
                "fk_mixed",
                "public",
                "Orders",
                "cust_id",
                "public",
                "customers",
                "id",
            ),
            fk_row(
                "fk_link", "public", "Orders", "base_id", "public", "orders", "id",
            ),
        ]);

        // Exact match wins over case-insensitive collision.
        let out = find(edges.clone(), "Orders", "customers", "public", "public", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["table"], "Orders");
        assert_eq!(out["path"][0]["constraint_name"], "fk_mixed");

        // Case-distinct tables in the same schema are distinct endpoints.
        let out = find(edges.clone(), "orders", "Orders", "public", "public", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["table"], "orders");
        assert_eq!(out["to"]["table"], "Orders");
        assert_eq!(out["path"][0]["constraint_name"], "fk_link");

        // Unquoted `ORDERS` has no exact match and collides case-insensitively.
        let err = find(edges.clone(), "ORDERS", "customers", "public", "public", 3).unwrap_err();
        assert_eq!(
            downcast(&err),
            &RelationshipError::AmbiguousTable {
                param: "from_table",
                schema_param: "from_schema",
                input: "public.ORDERS".to_owned(),
                candidates: vec!["public.Orders".to_owned(), "public.orders".to_owned()],
            }
        );

        // Double-quoted `"ORDERS"` opts into exact-case matching only -> does not fold.
        let out = find(edges, "\"ORDERS\"", "customers", "public", "public", 3).unwrap();
        assert_eq!(out["found"], false);
        assert!(
            out["note"]
                .as_str()
                .unwrap()
                .contains("No visible declared foreign keys involve \"public.ORDERS\"")
        );
    }

    #[test]
    fn partial_exact_schema_and_table_resolution() {
        // Oracle-style uppercase owner with both mixed-case and uppercase tables.
        let edges = qr(vec![
            fk_row("FK1", "SMOKE", "Orders", "CID", "SMOKE", "CUSTOMERS", "ID"),
            fk_row("FK2", "SMOKE", "ORDERS", "CID", "SMOKE", "CUSTOMERS", "ID"),
        ]);

        // Unquoted lowercase schema `smoke` + exact table `Orders` picks `SMOKE.Orders`.
        let out = find(edges, "Orders", "customers", "smoke", "smoke", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["qualified"], "SMOKE.Orders");
        assert_eq!(out["path"][0]["constraint_name"], "FK1");
    }

    #[test]
    fn prefers_useful_shortest_paths_over_shared_parent_and_hubs() {
        // 1. Junction table (reverse -> forward, 0 peaks) beats shared parent (forward -> reverse, 1 peak).
        let junction_vs_parent = qr(vec![
            fk_row(
                "fk_o_tenant",
                "public",
                "orders",
                "tenant_id",
                "public",
                "tenants",
                "id",
            ),
            fk_row(
                "fk_p_tenant",
                "public",
                "products",
                "tenant_id",
                "public",
                "tenants",
                "id",
            ),
            fk_row(
                "fk_oi_order",
                "public",
                "order_items",
                "order_id",
                "public",
                "orders",
                "id",
            ),
            fk_row(
                "fk_oi_product",
                "public",
                "order_items",
                "product_id",
                "public",
                "products",
                "id",
            ),
        ]);
        let out = find(junction_vs_parent, "orders", "products", "", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 2);
        assert_eq!(out["path"][0]["to_table"], "order_items");
        assert_eq!(out["alternative_shortest_paths"], 1);

        // 2. When both 2-hop paths are shared-parent peaks, prefer the lower-degree domain table over a hub.
        let hub_vs_domain = qr(vec![
            fk_row(
                "fk_inv_user",
                "public",
                "invoices",
                "created_by",
                "public",
                "users",
                "id",
            ),
            fk_row(
                "fk_pay_user",
                "public",
                "payments",
                "created_by",
                "public",
                "users",
                "id",
            ),
            fk_row(
                "fk_a_user",
                "public",
                "audit",
                "created_by",
                "public",
                "users",
                "id",
            ),
            fk_row(
                "fk_b_user",
                "public",
                "notes",
                "created_by",
                "public",
                "users",
                "id",
            ),
            fk_row(
                "fk_c_user",
                "public",
                "tasks",
                "created_by",
                "public",
                "users",
                "id",
            ),
            fk_row(
                "fk_inv_ord",
                "public",
                "invoices",
                "order_id",
                "public",
                "orders",
                "id",
            ),
            fk_row(
                "fk_pay_ord",
                "public",
                "payments",
                "order_id",
                "public",
                "orders",
                "id",
            ),
        ]);
        let out = find(hub_vs_domain, "invoices", "payments", "", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 2);
        assert_eq!(out["path"][0]["to_table"], "orders");
        assert_eq!(out["alternative_shortest_paths"], 1);

        // 3. Same-schema intermediate table beats cross-schema intermediate table when peaks & degree tie.
        let schema_tie = qr(vec![
            fk_row("fk_a_x", "sales", "a", "x_id", "audit", "bridge_a", "id"),
            fk_row("fk_x_b", "audit", "bridge_a", "b_id", "sales", "b", "id"),
            fk_row("fk_a_y", "sales", "a", "y_id", "sales", "bridge_z", "id"),
            fk_row("fk_y_b", "sales", "bridge_z", "b_id", "sales", "b", "id"),
        ]);
        let out = find(schema_tie, "sales.a", "sales.b", "", "", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["path"][0]["to_schema"], "sales");
        assert_eq!(out["path"][0]["to_table"], "bridge_z");

        // 4. Direct mutual FKs prefer forward over reverse.
        let mutual = qr(vec![
            fk_row(
                "fk_emp_dept",
                "public",
                "employees",
                "dept_id",
                "public",
                "departments",
                "id",
            ),
            fk_row(
                "fk_dept_mgr",
                "public",
                "departments",
                "manager_id",
                "public",
                "employees",
                "id",
            ),
        ]);
        let out = find(mutual.clone(), "employees", "departments", "", "", 3).unwrap();
        assert_eq!(out["path"][0]["direction"], "forward");
        assert_eq!(out["path"][0]["constraint_name"], "fk_emp_dept");
        assert_eq!(out["alternative_shortest_paths"], 1);

        let out = find(mutual, "departments", "employees", "", "", 3).unwrap();
        assert_eq!(out["path"][0]["direction"], "forward");
        assert_eq!(out["path"][0]["constraint_name"], "fk_dept_mgr");
    }

    #[test]
    fn parallel_fks_are_deterministic_regardless_of_row_order() {
        let row_b = fk_row(
            "fk_orders_shipping",
            "public",
            "orders",
            "shipping_address_id",
            "public",
            "addresses",
            "id",
        );
        let row_a = fk_row(
            "fk_orders_billing",
            "public",
            "orders",
            "billing_address_id",
            "public",
            "addresses",
            "id",
        );

        let out1 = find(
            qr(vec![row_b.clone(), row_a.clone()]),
            "orders",
            "addresses",
            "",
            "",
            3,
        )
        .unwrap();
        let out2 = find(qr(vec![row_a, row_b]), "orders", "addresses", "", "", 3).unwrap();
        assert_eq!(out1, out2);
        assert_eq!(out1["path"][0]["constraint_name"], "fk_orders_billing");
        assert_eq!(out1["alternative_shortest_paths"], 1);
    }

    #[test]
    fn truncated_graph_warns_explicitly_without_false_certainty() {
        let edges = truncated_qr(
            vec![fk_row("fk_a_b", "public", "a", "b_id", "public", "b", "id")],
            Some("row limit"),
        );

        // Path found in truncated graph: warns that shorter/alternative paths or composite columns may be missing.
        let found = find(edges.clone(), "a", "b", "", "", 3).unwrap();
        assert_eq!(found["found"], true);
        assert_eq!(found["truncated"], true);
        assert_eq!(found["truncated_reason"], "row limit");
        let warn = found["warning"].as_str().unwrap();
        assert!(warn.contains("truncated (row limit)"), "{warn}");
        assert!(warn.contains("shorter path"), "{warn}");
        assert!(warn.contains("composite-key"), "{warn}");

        // Unseen table in truncated graph: returns found=false + explicit warning (no false certainty).
        let unseen = find(edges, "a", "missing_beyond_cap", "", "", 3).unwrap();
        assert_eq!(unseen["found"], false);
        assert_eq!(unseen["truncated"], true);
        assert_eq!(unseen["truncated_reason"], "row limit");
        assert!(unseen["warning"].as_str().unwrap().contains("omitted"));
        assert!(
            unseen["note"]
                .as_str()
                .unwrap()
                .contains("did not appear in the truncated foreign-key edge set")
        );

        // Both tables present in truncated graph, disconnected: warns that path may exist in omitted rows.
        let disconnected = truncated_qr(
            vec![
                fk_row("fk_a_b", "public", "a", "b_id", "public", "b", "id"),
                fk_row("fk_c_d", "public", "c", "d_id", "public", "d", "id"),
            ],
            Some("byte limit"),
        );
        let no_path = find(disconnected, "a", "d", "", "", 3).unwrap();
        assert_eq!(no_path["found"], false);
        assert_eq!(no_path["truncated"], true);
        assert_eq!(no_path["truncated_reason"], "byte limit");
        assert!(
            no_path["warning"]
                .as_str()
                .unwrap()
                .contains("truncated (byte limit)")
        );
        assert!(
            no_path["note"]
                .as_str()
                .unwrap()
                .contains("in the loaded foreign-key edges")
        );

        // Empty truncated graph without a reason string still marks truncated + warns.
        let empty_trunc = truncated_qr(Vec::new(), None);
        let out = find(empty_trunc, "a", "b", "", "", 3).unwrap();
        assert_eq!(out["found"], false);
        assert_eq!(out["truncated"], true);
        assert!(out.get("truncated_reason").is_none());
        assert!(out["warning"].as_str().unwrap().contains("truncated"));
    }

    #[test]
    fn non_truncated_not_found_and_depth_limit() {
        // 4-hop chain: t0 -> t1 -> t2 -> t3 -> t4
        let edges = qr(vec![
            fk_row("f1", "public", "t0", "t1_id", "public", "t1", "id"),
            fk_row("f2", "public", "t1", "t2_id", "public", "t2", "id"),
            fk_row("f3", "public", "t2", "t3_id", "public", "t3", "id"),
            fk_row("f4", "public", "t3", "t4_id", "public", "t4", "id"),
        ]);

        let shallow = find(edges.clone(), "t0", "t4", "", "", 3).unwrap();
        assert_eq!(shallow["found"], false);
        assert!(shallow.get("hop_count").is_none());
        assert!(shallow.get("join_sql").is_none());
        assert!(shallow.get("truncated").is_none());
        assert!(shallow.get("warning").is_none());
        assert_eq!(shallow["path"], json!([]));
        assert!(shallow["note"].as_str().unwrap().contains("within 3 hops"));

        let deep = find(edges.clone(), "t0", "t4", "", "", 4).unwrap();
        assert_eq!(deep["found"], true);
        assert_eq!(deep["hop_count"], 4);

        // Empty non-truncated graph.
        let empty = find(qr(Vec::new()), "orders", "customers", "", "", 3).unwrap();
        assert_eq!(empty["found"], false);
        assert!(
            empty["note"]
                .as_str()
                .unwrap()
                .contains("No visible declared foreign keys")
        );

        // Table without visible FKs on non-truncated graph.
        let isolated = find(edges, "t0", "audit_logs", "", "", 3).unwrap();
        assert_eq!(isolated["found"], false);
        assert_eq!(isolated["from"]["qualified"], "public.t0");
        assert_eq!(isolated["to"]["qualified"], "audit_logs");
        assert!(isolated["note"].as_str().unwrap().contains("audit_logs"));
    }

    #[test]
    fn validates_inputs_same_names_identifiers_and_edge_rows() {
        let edges = qr(vec![
            fk_row(
                "fk1",
                "public",
                "orders",
                "cust_id",
                "public",
                "customers",
                "id",
            ),
            fk_row(
                "fk_self",
                "public",
                "employees",
                "mgr_id",
                "public",
                "employees",
                "id",
            ),
        ]);

        // Missing or blank table inputs, including a byte-order mark.
        assert_eq!(
            downcast(&find(edges.clone(), " \u{feff} ", "customers", "", "", 3).unwrap_err()),
            &RelationshipError::MissingTable {
                param: "from_table"
            }
        );
        assert_eq!(
            downcast(&find(edges.clone(), "orders", "   ", "", "", 3).unwrap_err()),
            &RelationshipError::MissingTable { param: "to_table" }
        );

        // Invalid max_depth.
        for bad_depth in [0, 7, usize::MAX] {
            assert_eq!(
                downcast(
                    &find(edges.clone(), "orders", "customers", "", "", bad_depth).unwrap_err()
                ),
                &RelationshipError::InvalidMaxDepth {
                    max_depth: bad_depth,
                    min: MIN_DEPTH,
                    max: MAX_DEPTH,
                }
            );
        }

        // Invalid identifier syntax.
        for bad in [
            ".orders",
            "public.",
            "db.public.orders",
            "\"unclosed",
            "[unclosed",
            "\"\"",
            "[]",
            "\"public\"extra",
            "pub\"lic",
            "public..orders",
        ] {
            let err = find(edges.clone(), bad, "customers", "", "", 3).unwrap_err();
            assert!(
                matches!(
                    downcast(&err),
                    RelationshipError::InvalidIdentifier {
                        param: "from_table",
                        ..
                    }
                ),
                "{bad}: {err}"
            );
        }
        let bad_schema =
            find(edges.clone(), "orders", "customers", "\"unclosed", "", 3).unwrap_err();
        assert!(matches!(
            downcast(&bad_schema),
            RelationshipError::InvalidIdentifier {
                param: "from_schema",
                ..
            }
        ));

        // Conflicting schema vs consistent redundant schema.
        let conflict =
            find(edges.clone(), "sales.orders", "customers", "public", "", 3).unwrap_err();
        assert_eq!(
            downcast(&conflict),
            &RelationshipError::ConflictingSchema {
                table_param: "from_table",
                schema_param: "from_schema",
                table_schema: "sales".to_owned(),
                explicit_schema: "public".to_owned(),
            }
        );
        assert_eq!(
            find(edges.clone(), "public.orders", "customers", "public", "", 3).unwrap()["found"],
            true
        );

        // Same table: syntactic, cross-form, case-folded, and self-referencing.
        for (ft, tt, fs, ts, want_table) in [
            ("orders", "orders", "", "", "orders"),
            ("public.orders", "orders", "", "public", "public.orders"),
            ("orders", "ORDERS", "", "", "public.orders"),
            ("orders", "public.orders", "", "", "public.orders"),
            ("employees", "employees", "", "", "employees"),
            ("employees", "EMPLOYEES", "", "", "public.employees"),
        ] {
            let err = find(edges.clone(), ft, tt, fs, ts, 3).unwrap_err();
            assert_eq!(
                downcast(&err),
                &RelationshipError::SameTable {
                    table: want_table.to_owned()
                },
                "{ft} / {tt} / {fs} / {ts}"
            );
        }

        // Self-referencing FK still registers node as known (no panic, cleanly not connected).
        let self_to_other = find(edges, "employees", "orders", "", "", 3).unwrap();
        assert_eq!(self_to_other["found"], false);
        assert_eq!(self_to_other["from"]["qualified"], "public.employees");

        // Malformed edge rows.
        for bad_row in [
            json!("not an object"),
            json!({"from_schema": "public"}),
            json!({
                "constraint_name": "fk",
                "from_schema": "public",
                "from_table": 123,
                "column_name": "a",
                "ref_schema": "public",
                "ref_table": "b",
                "ref_column": "id"
            }),
            json!({
                "constraint_name": "   ",
                "from_schema": "public",
                "from_table": "a",
                "column_name": "b_id",
                "ref_schema": "public",
                "ref_table": "b",
                "ref_column": "id"
            }),
        ] {
            let err = find(qr(vec![bad_row.clone()]), "a", "b", "", "", 3).unwrap_err();
            assert!(
                matches!(
                    downcast(&err),
                    RelationshipError::InvalidEdgeRow { row_index: 0, .. }
                ),
                "{bad_row}: {err}"
            );
        }
    }

    #[test]
    fn dense_layered_graph_and_cycles_stay_bounded_and_fast() {
        // 6-hop layered DAG: start -> 12 nodes per layer -> target => 12^5 = 248,832 shortest paths,
        // plus backward cycle edges and mismatched QueryResult.row_count.
        let width = 12usize;
        let mut rows = Vec::new();
        for i in 0..width {
            rows.push(fk_row(
                &format!("fk_0_{i}"),
                "public",
                "start",
                "id",
                "public",
                &format!("l1_{i:02}"),
                "id",
            ));
            rows.push(fk_row(
                &format!("fk_5_{i}"),
                "public",
                &format!("l5_{i:02}"),
                "id",
                "public",
                "target",
                "id",
            ));
        }
        for layer in 1..5 {
            for i in 0..width {
                for j in 0..width {
                    rows.push(fk_row(
                        &format!("fk_{layer}_{i}_{j}"),
                        "public",
                        &format!("l{layer}_{i:02}"),
                        "id",
                        "public",
                        &format!("l{}_{j:02}", layer + 1),
                        "id",
                    ));
                }
            }
        }
        // Add cycle edges back to start.
        rows.push(fk_row(
            "fk_cycle", "public", "l3_00", "id", "public", "start", "id",
        ));

        let mut edges = qr(rows);
        edges.row_count = 0; // Deliberately mismatched metadata; must never panic.

        let out = find(edges, "start", "target", "", "", MAX_DEPTH).unwrap();
        assert_eq!(out["found"], true);
        // Because l3_00 -> start creates a 4-hop shortcut (start <- l3_00 -> l4 -> l5 -> target)!
        assert_eq!(out["hop_count"], 4);
        assert_eq!(out["path"][0]["direction"], "reverse");
        assert_eq!(out["path"][0]["to_table"], "l3_00");
        assert_eq!(out["alternative_shortest_paths"], (width * width) - 1);
    }

    #[test]
    fn six_hop_dense_dag_counts_exact_alternatives_without_blowup() {
        let width = 10usize;
        let mut rows = Vec::new();
        for i in 0..width {
            rows.push(fk_row(
                &format!("fk_0_{i}"),
                "public",
                "start",
                "id",
                "public",
                &format!("l1_{i:02}"),
                "id",
            ));
            rows.push(fk_row(
                &format!("fk_5_{i}"),
                "public",
                &format!("l5_{i:02}"),
                "id",
                "public",
                "target",
                "id",
            ));
        }
        for layer in 1..5 {
            for i in 0..width {
                for j in 0..width {
                    rows.push(fk_row(
                        &format!("fk_{layer}_{i}_{j}"),
                        "public",
                        &format!("l{layer}_{i:02}"),
                        "id",
                        "public",
                        &format!("l{}_{j:02}", layer + 1),
                        "id",
                    ));
                }
            }
        }

        let out = find(qr(rows), "start", "target", "", "", MAX_DEPTH).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 6);
        assert_eq!(out["alternative_shortest_paths"], 10usize.pow(5) - 1);
    }

    #[test]
    fn literal_dotted_table_name_with_explicit_schema_and_unicode_folding() {
        let edges = qr(vec![fk_row(
            "fk_v1_cafe",
            "public",
            "v1.orders",
            "cafe_id",
            "public",
            "Café",
            "id",
        )]);

        // Unquoted `v1.orders` with explicit schema `public` resolves to literal `public."v1.orders"`.
        // Unicode `café` folds case-insensitively to `Café` and preserves exact catalog case.
        let out = find(edges, "v1.orders", "café", "public", "public", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["from"]["schema"], "public");
        assert_eq!(out["from"]["table"], "v1.orders");
        assert_eq!(out["from"]["qualified"], "public.\"v1.orders\"");
        assert_eq!(out["to"]["table"], "Café");
        assert_eq!(out["to"]["qualified"], "public.\"Café\"");
    }

    #[test]
    fn same_constraint_name_on_distinct_tables_in_same_schema_stays_separate() {
        // PostgreSQL allows two tables in the same schema to share a constraint name.
        let edges = qr(vec![
            fk_row(
                "fk_user", "public", "orders", "user_id", "public", "users", "id",
            ),
            fk_row(
                "fk_user", "public", "invoices", "user_id", "public", "users", "id",
            ),
        ]);

        let out = find(edges, "orders", "invoices", "public", "public", 3).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["hop_count"], 2);
        assert_eq!(out["path"][0]["from_table"], "orders");
        assert_eq!(out["path"][0]["to_table"], "users");
        assert_eq!(out["path"][0]["columns"].as_array().unwrap().len(), 1);
        assert_eq!(out["path"][1]["from_table"], "users");
        assert_eq!(out["path"][1]["to_table"], "invoices");
        assert_eq!(out["path"][1]["columns"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn many_ambiguity_candidates_are_summarized_in_display() {
        let rows: Vec<Value> = (0..12)
            .map(|i| {
                fk_row(
                    "fk",
                    &format!("s{i:02}"),
                    "orders",
                    "cid",
                    &format!("s{i:02}"),
                    "customers",
                    "id",
                )
            })
            .collect();

        let err = find(qr(rows), "orders", "s00.customers", "", "", 3).unwrap_err();
        let typed = downcast(&err);
        match typed {
            RelationshipError::AmbiguousTable { candidates, .. } => {
                assert_eq!(candidates.len(), 12);
                assert_eq!(candidates[0], "s00.orders");
                assert_eq!(candidates[11], "s11.orders");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("(+2 more)"), "{msg}");
        assert!(msg.contains("s09.orders"), "{msg}");
        assert!(!msg.contains("s10.orders"), "{msg}");
    }

    #[test]
    fn unquoted_spaced_table_and_max_depth_one_singular_note_and_to_ambiguity() {
        let edges = qr(vec![
            fk_row(
                "fk_items_order",
                "dbo",
                "Order Items",
                "OrderId",
                "dbo",
                "Orders",
                "Id",
            ),
            fk_row(
                "fk_order_cust",
                "dbo",
                "Orders",
                "CustomerId",
                "dbo",
                "Customers",
                "Id",
            ),
            fk_row(
                "fk_arch_cust",
                "archive",
                "Customers",
                "ParentId",
                "archive",
                "Accounts",
                "Id",
            ),
        ]);

        // Unquoted spaced table name passed straight from `list_tables`.
        let one_hop = find(edges.clone(), "Order Items", "Orders", "dbo", "dbo", 1).unwrap();
        assert_eq!(one_hop["found"], true);
        assert_eq!(one_hop["hop_count"], 1);
        assert_eq!(one_hop["from"]["qualified"], "dbo.\"Order Items\"");

        // Depth 1 cannot reach 2-hop target and uses singular "1 hop".
        let too_far = find(edges.clone(), "Order Items", "Customers", "dbo", "dbo", 1).unwrap();
        assert_eq!(too_far["found"], false);
        assert!(
            too_far["note"].as_str().unwrap().contains("within 1 hop."),
            "{}",
            too_far["note"]
        );

        // Ambiguity on `to_table` names `to_table` and `to_schema`.
        let err = find(edges, "dbo.Orders", "Customers", "", "", 3).unwrap_err();
        assert_eq!(
            downcast(&err),
            &RelationshipError::AmbiguousTable {
                param: "to_table",
                schema_param: "to_schema",
                input: "Customers".to_owned(),
                candidates: vec!["archive.Customers".to_owned(), "dbo.Customers".to_owned(),],
            }
        );
        assert!(err.to_string().contains("specify to_schema"));
    }
}
