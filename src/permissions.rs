//! SQL classification and the permission gate.
//!
//! This is the security-critical core: every statement the agent authors passes
//! through `authorize` before it reaches a database. It is a guard, not a
//! sandbox; pair it with a least-privilege database user.
//!
//! It works in two steps. `lex` splits the SQL into tokens by the quoting and
//! comment rules of the connection's own dialect, so text hidden in a literal
//! is never read as SQL and live SQL is never mistaken for a literal. The
//! classifier then walks those tokens by structure. It is not a full parser:
//! where the database would reject a statement anyway the classification does
//! not matter, and where the text is ambiguous it is refused.

use std::collections::BTreeSet;
use std::fmt;

use anyhow::{Result, bail};

use crate::drivers::SqlDriver;

/// A classified SQL operation (CRUD). The declaration order is the canonical
/// order, so a `PermSet` iterates read, create, update, delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    Read,
    Create,
    Update,
    Delete,
}

impl Op {
    /// Every operation, in canonical order.
    pub const ALL: [Op; 4] = [Op::Read, Op::Create, Op::Update, Op::Delete];

    /// The lower-case name used in DB_PERMISSIONS, messages and the audit log.
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Read => "read",
            Op::Create => "create",
            Op::Update => "update",
            Op::Delete => "delete",
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The set of operations the agent is allowed to perform.
pub type PermSet = BTreeSet<Op>;

/// Parses a comma-separated permission list like "read,create". Empty input
/// defaults to read-only. Unknown tokens are an error.
pub fn parse_perms(s: &str) -> Result<PermSet> {
    let mut ps = PermSet::new();
    for raw in s.split(',') {
        let tok = raw.trim().to_lowercase();
        if tok.is_empty() {
            continue;
        }
        let Some(op) = Op::ALL.into_iter().find(|op| op.as_str() == tok) else {
            bail!("unknown permission \"{tok}\" (valid: read, create, update, delete)");
        };
        ps.insert(op);
    }
    if ps.is_empty() {
        ps.insert(Op::Read);
    }
    Ok(ps)
}

/// Lists permitted ops in canonical order, e.g. "read, delete".
pub fn perms_to_string(ps: &PermSet) -> String {
    ps.iter()
        .map(|op| op.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What an authorized statement does, and so how to run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementPlan {
    /// Every operation performed, without repeats, in the order found.
    pub ops: Vec<Op>,

    /// Whether any part of the statement modifies data, CTEs included.
    pub writes: bool,

    /// Whether the outer statement yields a result set. Independent of
    /// `writes`: INSERT ... RETURNING does both.
    pub returns_rows: bool,

    /// A data-modifying CTE or another secondary write whose count is not
    /// covered by the main command's affected-row count.
    pub has_secondary_write: bool,
}

/// Classifies `sql` and verifies every operation it performs is allowed on the
/// connection. UPDATE/DELETE with no top-level WHERE clause is denied unless
/// `allow_unfiltered` is set.
pub fn authorize(
    sql: &str,
    driver: SqlDriver,
    perms: &PermSet,
    allow_unfiltered: bool,
) -> Result<StatementPlan> {
    let found = classify(sql, driver)?;
    for op in &found.ops {
        if !perms.contains(op) {
            bail!(
                "operation \"{op}\" is not permitted (allowed: {})",
                perms_to_string(perms)
            );
        }
    }
    if found.unfiltered && !allow_unfiltered {
        bail!(
            "UPDATE/DELETE without a WHERE clause is not permitted on this connection (set DB_ALLOW_UNFILTERED_WRITES=true to override)"
        );
    }
    Ok(StatementPlan {
        writes: found.ops.iter().any(|op| *op != Op::Read),
        ops: found.ops,
        returns_rows: found.returns_rows,
        has_secondary_write: found.nested_write,
    })
}

// ---------------------------------------------------------------------------
// Classifier
// ---------------------------------------------------------------------------

/// What one statement scope does.
#[derive(Debug, Default)]
struct Found {
    ops: Vec<Op>,
    /// The operation of the scope's own verb, leaving out anything nested.
    main: Option<Op>,
    /// An UPDATE/DELETE, here or nested, has no top-level WHERE.
    unfiltered: bool,
    returns_rows: bool,
    nested_write: bool,
}

impl Found {
    fn add(&mut self, op: Op) {
        if !self.ops.contains(&op) {
            self.ops.push(op);
        }
    }

    /// Takes over what a nested scope does, but not its result set.
    fn absorb(&mut self, nested: &Found) {
        for op in &nested.ops {
            self.add(*op);
        }
        self.unfiltered |= nested.unfiltered;
        self.nested_write |= nested.nested_write || nested.main != Some(Op::Read);
    }
}

fn classify(sql: &str, driver: SqlDriver) -> Result<Found> {
    let lexed = lex(sql, driver)?;
    let mut toks = lexed.as_slice();
    if driver == SqlDriver::Oracle
        && is_word(toks.first(), "WITH")
        && (is_word(toks.get(1), "FUNCTION") || is_word(toks.get(1), "PROCEDURE"))
        && is_name(toks.get(2))
        && !is_word(toks.get(2), "AS")
    {
        bail!("PL/SQL declarations in a WITH clause are not permitted");
    }
    while let [rest @ .., Token::Semi] = toks {
        toks = rest;
    }
    // ";WITH c AS ..." is a common SQL Server idiom.
    while driver == SqlDriver::SqlServer
        && let [Token::Semi, rest @ ..] = toks
    {
        toks = rest;
    }
    if toks.contains(&Token::Semi) {
        bail!("only one statement per call is allowed");
    }
    classify_stmt(toks, driver)
}

/// Classifies one statement scope by its leading verb, so a write verb only
/// counts in verb position and never as an identifier.
fn classify_stmt(toks: &[Token], driver: SqlDriver) -> Result<Found> {
    let verb = match toks.first() {
        None => bail!("empty statement"),
        Some(Token::Open) => return classify_parenthesised(toks, driver),
        Some(Token::Word(verb)) => verb.as_str(),
        Some(_) => bail!(
            "the statement does not start with a keyword; only SELECT, INSERT, UPDATE and DELETE are allowed"
        ),
    };
    let rest = &toks[1..];
    let op = match verb {
        "SELECT" | "VALUES" | "TABLE" => Op::Read,
        "INSERT" => Op::Create,
        "UPDATE" => Op::Update,
        "DELETE" => Op::Delete,
        "WITH" => return classify_with(rest, driver),
        _ => bail!(
            "statement type \"{verb}\" is not permitted; only SELECT, INSERT, UPDATE and DELETE are allowed"
        ),
    };
    if driver == SqlDriver::SqlServer && op == Op::Update && is_word(rest.first(), "STATISTICS") {
        bail!("statement type \"UPDATE STATISTICS\" is not permitted");
    }

    let mut found = Found {
        main: Some(op),
        ..Found::default()
    };
    found.add(op);
    scan_scope(rest, op, driver, &mut found)?;
    if op == Op::Read {
        found.returns_rows = true;
        return Ok(found);
    }
    if matches!(op, Op::Update | Op::Delete) {
        found.unfiltered |= !has_top_level(rest, &["WHERE"]);
    }
    match driver {
        SqlDriver::Pgx => {
            found.returns_rows = has_top_level(rest, &["RETURNING"]);
            // INSERT ... ON CONFLICT ... DO UPDATE
            if op == Op::Create && has_top_level(rest, &["DO", "UPDATE"]) {
                found.add(Op::Update);
            }
        }
        SqlDriver::SqlServer => {
            let output = output_clause(rest, op);
            found.returns_rows = output.returns_rows;
            if output.into_table {
                found.add(Op::Create);
                found.nested_write = true;
            }
        }
        SqlDriver::Oracle => {
            if has_oracle_returning(rest, op) {
                bail!(
                    "RETURNING is not supported on Oracle connections: Oracle only returns the values into bind variables, which cannot be supplied here. Remove the clause and SELECT the rows separately"
                );
            }
            // DML error logging inserts the rejected rows into another table.
            if has_top_level(rest, &["LOG", "ERRORS"]) {
                found.add(Op::Create);
                found.nested_write = true;
            }
        }
    }
    Ok(found)
}

/// Classifies "( query ) ...", such as "(SELECT 1) UNION (SELECT 2)". Only a
/// query can be parenthesised.
fn classify_parenthesised(toks: &[Token], driver: SqlDriver) -> Result<Found> {
    let close = matching_close(toks, 0);
    let mut found = classify_stmt(&toks[1..close], driver)?;
    if found.main != Some(Op::Read) {
        bail!("only a query can be wrapped in parentheses");
    }
    scan_scope(&toks[close + 1..], Op::Read, driver, &mut found)?;
    Ok(found)
}

/// Classifies what follows WITH: every CTE body, then the main statement.
/// Anything that does not have the shape of a CTE list is an error, preserving
/// default-deny.
fn classify_with(toks: &[Token], driver: SqlDriver) -> Result<Found> {
    let mut found = Found::default();
    let mut i = 0;
    // RECURSIVE is also a valid CTE name in postgres.
    if is_word(toks.first(), "RECURSIVE") && is_name(toks.get(1)) && !is_word(toks.get(1), "AS") {
        i = 1;
    }
    loop {
        if !is_name(toks.get(i)) {
            bail!("expected a CTE name in the WITH clause");
        }
        // SQL Server's WITH XMLNAMESPACES ('uri' AS ns), c AS (...) has no body.
        let namespaces = is_word(toks.get(i), "XMLNAMESPACES");
        i = skip_parens(toks, i + 1);
        if is_word(toks.get(i), "AS") {
            i += 1;
            i += usize::from(is_word(toks.get(i), "NOT"));
            i += usize::from(is_word(toks.get(i), "MATERIALIZED"));
            if toks.get(i) != Some(&Token::Open) {
                bail!("expected a parenthesised CTE body after AS in the WITH clause");
            }
            let close = matching_close(toks, i);
            found.absorb(&classify_stmt(&toks[i + 1..close], driver)?);
            i = skip_search_and_cycle(toks, close + 1);
        } else if !namespaces {
            bail!("expected AS after the CTE name in the WITH clause");
        }
        if toks.get(i) != Some(&Token::Comma) {
            break;
        }
        i += 1;
    }
    let main = toks.get(i..).unwrap_or_default();
    if main.is_empty() || is_word(main.first(), "WITH") {
        bail!("could not find the main statement after WITH");
    }
    let main = classify_stmt(main, driver)?;
    for op in &main.ops {
        found.add(*op);
    }
    found.main = main.main;
    found.unfiltered |= main.unfiltered;
    found.nested_write |= main.nested_write;
    found.returns_rows = main.returns_rows;
    Ok(found)
}

/// Skips the SEARCH and CYCLE clauses that may follow a recursive CTE's body.
/// They hold only names and constants.
fn skip_search_and_cycle(toks: &[Token], mut i: usize) -> usize {
    let after = |word: &str, from: usize| {
        (from..toks.len())
            .find(|i| is_word(toks.get(*i), word))
            .map_or(toks.len(), |i| i + 2)
    };
    for clause in ["SEARCH", "CYCLE"] {
        if !is_word(toks.get(i), clause) {
            continue;
        }
        i = after("SET", i);
        if is_word(toks.get(i), "TO") {
            i = after("DEFAULT", i);
        }
        if is_word(toks.get(i), "USING") {
            i += 2;
        }
    }
    i
}

/// Walks the tokens after a statement's verb, at every depth. It classifies
/// writes nested in parentheses and refuses SELECT ... INTO, an UPDATE that is
/// not a data update, and on SQL Server the start of another statement.
fn scan_scope(toks: &[Token], main: Op, driver: SqlDriver, found: &mut Found) -> Result<()> {
    let mut depth = 0_usize;
    // INSERT takes one source: a VALUES list or a query.
    let mut source_pending = main == Op::Create;
    let mut set_pending = main == Op::Update;
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            Token::Open => {
                if opens_nested_write(toks, i, driver) {
                    let close = matching_close(toks, i);
                    found.absorb(&classify_stmt(&toks[i + 1..close], driver)?);
                    i = close + 1;
                    continue;
                }
                if depth == 0 && !is_word(before(toks, i), "TOP") && opens_query(&toks[i..]) {
                    source_pending = false;
                }
                depth += 1;
            }
            Token::Close => depth -= 1,
            Token::Word(w) if main == Op::Read && w == "INTO" => {
                bail!("SELECT ... INTO creates a table and is not permitted");
            }
            Token::Word(w) if set_pending && depth == 0 && w == "SET" => set_pending = false,
            Token::Word(w) if driver == SqlDriver::SqlServer => {
                let second_statement = match w.as_str() {
                    "VALUES" if depth == 0 => {
                        source_pending = false;
                        false
                    }
                    "SELECT" if depth == 0 => {
                        !follows_set_operator(toks, i) && !std::mem::take(&mut source_pending)
                    }
                    _ => starts_tsql_statement(toks, i, depth),
                };
                if second_statement {
                    bail!(
                        "only one statement per call is allowed: \"{w}\" starts another statement here (write [{w}] if it is a name)"
                    );
                }
            }
            _ => {}
        }
        i += 1;
    }
    if set_pending {
        bail!("UPDATE without a SET clause is not permitted");
    }
    Ok(())
}

/// Whether the '(' at `i` opens an INSERT, UPDATE or DELETE.
fn opens_nested_write(toks: &[Token], i: usize, driver: SqlDriver) -> bool {
    let Some(Token::Word(verb)) = toks.get(i + 1) else {
        return false;
    };
    if driver == SqlDriver::SqlServer {
        // The verbs are reserved, and DML can sit in a FROM clause:
        // INSERT INTO a SELECT id FROM (DELETE FROM b OUTPUT deleted.id) AS d.
        return match verb.as_str() {
            "INSERT" | "UPDATE" | "DELETE" => true,
            "MERGE" => !is_merge_hint(toks, i + 1),
            _ => false,
        };
    }
    // The verbs are valid column names in postgres, as in
    // json_to_record(j) AS (update int), so check the shape of a CTE body.
    let prev = before(toks, i);
    (is_word(prev, "AS") || is_word(prev, "MATERIALIZED"))
        && match verb.as_str() {
            "INSERT" | "MERGE" => is_word(toks.get(i + 2), "INTO"),
            "DELETE" => is_word(toks.get(i + 2), "FROM"),
            "UPDATE" => has_top_level(&toks[i + 1..matching_close(toks, i)], &["SET"]),
            _ => false,
        }
}

/// Whether `toks` starts with a parenthesised query.
fn opens_query(toks: &[Token]) -> bool {
    let first = toks.iter().find(|t| **t != Token::Open);
    ["SELECT", "VALUES", "WITH"]
        .iter()
        .any(|w| is_word(first, w))
}

fn follows_set_operator(toks: &[Token], i: usize) -> bool {
    let prev = before(toks, i);
    ["UNION", "EXCEPT", "INTERSECT"]
        .iter()
        .any(|w| is_word(prev, w))
        || (is_word(prev, "ALL") && i >= 2 && is_word(before(toks, i - 1), "UNION"))
}

/// The join hints INNER MERGE JOIN, OPTION (MERGE JOIN) and OPTION (MERGE UNION).
fn is_merge_hint(toks: &[Token], i: usize) -> bool {
    is_word(toks.get(i + 1), "JOIN") || is_word(toks.get(i + 1), "UNION")
}

/// Whether the word at `i`, past the statement's verb, starts another SQL
/// Server statement. T-SQL needs no terminator between the statements of a
/// batch, so "SELECT 1 DROP TABLE t" runs both. Every word here is reserved and
/// so cannot be an unquoted name. The statements that start with an unreserved
/// word (THROW, SEND, RECEIVE, a CTE's WITH) need a semicolon before them.
fn starts_tsql_statement(toks: &[Token], i: usize, depth: usize) -> bool {
    let Some(Token::Word(w)) = toks.get(i) else {
        return false;
    };
    let prev = before(toks, i);
    match w.as_str() {
        "INSERT" | "UPDATE" | "DELETE" | "SET" | "EXEC" | "EXECUTE" | "CREATE" | "ALTER"
        | "DROP" | "TRUNCATE" | "GRANT" | "REVOKE" | "DENY" | "ADD" | "TRIGGER" | "DECLARE"
        | "BEGIN" | "IF" | "WHILE" | "BREAK" | "CONTINUE" | "GOTO" | "RETURN" | "WAITFOR"
        | "PRINT" | "RAISERROR" | "COMMIT" | "ROLLBACK" | "SAVE" | "OPEN" | "CLOSE"
        | "DEALLOCATE" | "BACKUP" | "RESTORE" | "DUMP" | "LOAD" | "DBCC" | "KILL" | "SHUTDOWN"
        | "CHECKPOINT" | "RECONFIGURE" | "REVERT" | "SETUSER" | "READTEXT" | "WRITETEXT"
        | "UPDATETEXT" => true,
        "MERGE" => !is_merge_hint(toks, i),
        // OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY
        "FETCH" => !(is_word(prev, "ROWS") || is_word(prev, "ROW")),
        // OPTION (USE HINT (...)) and OPENROWSET(BULK ...)
        "USE" | "BULK" => depth == 0,
        // The ODBC escapes {call p} and {? = call p}
        "CALL" => {
            matches!(prev, Some(Token::Sym('{')))
                || (matches!(prev, Some(Token::Sym('=')))
                    && i >= 2
                    && matches!(before(toks, i - 1), Some(Token::Sym('?'))))
        }
        // END CONVERSATION @handle, not CASE ... END conversation
        "CONVERSATION" => {
            (is_word(prev, "END") || is_word(prev, "MOVE"))
                && match toks.get(i + 1) {
                    Some(Token::Literal) => true,
                    Some(Token::Word(next)) => next.starts_with('@'),
                    _ => false,
                }
        }
        _ => false,
    }
}

/// What a SQL Server OUTPUT clause does with the affected rows.
#[derive(Debug, Default, PartialEq, Eq)]
struct Output {
    returns_rows: bool,
    /// OUTPUT ... INTO inserts them into another table.
    into_table: bool,
}

/// Finds the OUTPUT clause in the tokens after a DML verb. OUTPUT is not
/// reserved, so it only counts where the clause can stand.
fn output_clause(toks: &[Token], op: Op) -> Output {
    let at = if op == Op::Update {
        let set = top_level(toks).position(|(_, t)| t.is("SET")).unwrap_or(0);
        top_level(toks)
            .skip(set)
            .take_while(|(_, t)| !["FROM", "WHERE", "OPTION"].iter().any(|w| t.is(w)))
            .find(|(i, t)| t.is("OUTPUT") && before(toks, *i).is_some_and(ends_operand))
            .map(|(i, _)| i)
    } else {
        let i = skip_dml_target(toks);
        is_word(toks.get(i), "OUTPUT").then_some(i)
    };
    let Some(at) = at else {
        return Output::default();
    };
    let list = &toks[at + 1..];
    let end = top_level(list).find(|(_, t)| {
        [
            "INTO", "VALUES", "SELECT", "DEFAULT", "FROM", "WHERE", "OPTION",
        ]
        .iter()
        .any(|w| t.is(w))
    });
    match end {
        Some((into, t)) if t.is("INTO") => Output {
            // A second OUTPUT clause may follow the INTO.
            returns_rows: is_word(list.get(into + skip_dml_target(&list[into..])), "OUTPUT"),
            into_table: true,
        },
        _ => Output {
            returns_rows: true,
            into_table: false,
        },
    }
}

/// Skips [TOP (n) [PERCENT]] [INTO | FROM] name [WITH (hints)] [(columns)].
fn skip_dml_target(toks: &[Token]) -> usize {
    let mut i = 0;
    if is_word(toks.first(), "TOP") {
        i = match toks.get(1) {
            Some(Token::Open) => skip_parens(toks, 1),
            _ => 2,
        };
        i += usize::from(is_word(toks.get(i), "PERCENT"));
    }
    i += usize::from(is_word(toks.get(i), "INTO") || is_word(toks.get(i), "FROM"));
    i += usize::from(is_name(toks.get(i)));
    while toks.get(i) == Some(&Token::Sym('.')) {
        i += 1;
        i += usize::from(is_name(toks.get(i)));
    }
    loop {
        let hints = is_word(toks.get(i), "WITH") && toks.get(i + 1) == Some(&Token::Open);
        let next = skip_parens(toks, i + usize::from(hints));
        if next == i {
            return i;
        }
        i = next;
    }
}

/// Whether Oracle DML has a RETURNING (or RETURN) clause. Neither word is
/// reserved for names, so it must follow a complete operand and have something
/// to return.
fn has_oracle_returning(toks: &[Token], op: Op) -> bool {
    // INSERT INTO t returning (a) VALUES (1) has an alias before its source.
    let from = match op {
        Op::Create => top_level(toks)
            .find(|(i, t)| t.is("VALUES") || t.is("SELECT") || opens_query(&toks[*i..]))
            .map_or(toks.len(), |(i, _)| i),
        _ => 0,
    };
    top_level(toks)
        .filter(|(i, t)| *i > from && (t.is("RETURNING") || t.is("RETURN")))
        .any(|(i, _)| {
            before(toks, i).is_some_and(ends_operand)
                && match toks.get(i + 1) {
                    None | Some(Token::Comma) => false,
                    Some(Token::Word(next)) => !CLAUSE_WORDS.contains(&next.as_str()),
                    Some(_) => true,
                }
        })
}

/// Words that start a clause, so what stands before them is complete.
const CLAUSE_WORDS: [&str; 26] = [
    "SET",
    "VALUES",
    "SELECT",
    "FROM",
    "WHERE",
    "ON",
    "USING",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "GROUP",
    "ORDER",
    "HAVING",
    "CONNECT",
    "START",
    "UNION",
    "INTERSECT",
    "MINUS",
    "EXCEPT",
    "OFFSET",
    "FETCH",
    "LOG",
];

/// Other words that need an operand after them.
const OPERATOR_WORDS: [&str; 19] = [
    "INTO", "BY", "AS", "DISTINCT", "ALL", "ONLY", "AND", "OR", "NOT", "IN", "IS", "LIKE",
    "BETWEEN", "ESCAPE", "CASE", "WHEN", "THEN", "ELSE", "PRIOR",
];

/// Whether `t` can be the last token of an expression or a name, so that a word
/// after it is a keyword or an alias rather than another operand.
fn ends_operand(t: &Token) -> bool {
    match t {
        Token::Name | Token::Literal | Token::Close => true,
        Token::Word(w) => {
            !CLAUSE_WORDS.contains(&w.as_str()) && !OPERATOR_WORDS.contains(&w.as_str())
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An unquoted word, upper-cased. It may be a keyword or a name.
    Word(String),
    /// Certainly a name: quoted, or in a place where only a name can stand.
    Name,
    /// A string, number or positional parameter.
    Literal,
    /// '(', or a '[' that is not a quote.
    Open,
    /// ')', or a ']' that is not a quote.
    Close,
    Comma,
    Semi,
    /// Any other character.
    Sym(char),
}

impl Token {
    fn is(&self, word: &str) -> bool {
        matches!(self, Token::Word(w) if w == word)
    }
}

fn is_word(t: Option<&Token>, word: &str) -> bool {
    t.is_some_and(|t| t.is(word))
}

fn is_name(t: Option<&Token>) -> bool {
    matches!(t, Some(Token::Word(_) | Token::Name))
}

fn before(toks: &[Token], i: usize) -> Option<&Token> {
    toks.get(i.checked_sub(1)?)
}

/// The tokens outside any parentheses, with their indexes. The outermost
/// parentheses themselves are included.
fn top_level(toks: &[Token]) -> impl Iterator<Item = (usize, &Token)> {
    let mut depth = 0_usize;
    toks.iter().enumerate().filter(move |(_, t)| match t {
        Token::Open => {
            depth += 1;
            depth == 1
        }
        Token::Close => {
            depth -= 1;
            depth == 0
        }
        _ => depth == 0,
    })
}

/// Whether these words occur one after the other outside any parentheses.
fn has_top_level(toks: &[Token], words: &[&str]) -> bool {
    top_level(toks).any(|(i, _)| {
        words
            .iter()
            .enumerate()
            .all(|(n, w)| is_word(toks.get(i + n), w))
    })
}

/// The index of the ')' matching the '(' at `open`. `lex` refuses unbalanced
/// parentheses, so there always is one.
fn matching_close(toks: &[Token], open: usize) -> usize {
    top_level(&toks[open..])
        .nth(1)
        .map_or(toks.len(), |(i, _)| open + i)
}

/// The index after the parentheses opening at `i`, or `i` when none do.
fn skip_parens(toks: &[Token], i: usize) -> usize {
    if toks.get(i) == Some(&Token::Open) {
        matching_close(toks, i) + 1
    } else {
        i
    }
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

/// The deepest nesting of parentheses accepted. The classifier recurses into
/// them, so this bounds its stack.
const MAX_DEPTH: usize = 256;

/// Splits `sql` into tokens by the lexical rules of `driver`. Comments and
/// whitespace only separate tokens. Anything unterminated or unbalanced is an
/// error, as it is in the databases.
fn lex(sql: &str, driver: SqlDriver) -> Result<Vec<Token>> {
    use SqlDriver::{Oracle, Pgx, SqlServer};

    let b = sql.as_bytes();
    let mut toks: Vec<Token> = Vec::new();
    let mut depth = 0_usize;
    let mut i = 0;
    while let Some(c) = sql[i..].chars().next() {
        let next = b.get(i + 1).copied();
        match c {
            ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c' => i += 1,
            '-' if next == Some(b'-') => i = line_comment_end(sql, i, driver)?,
            '/' if next == Some(b'*') => i = block_comment_end(b, i, driver)?,
            '\'' => {
                i = quote_end(b, i, b'\'')?;
                toks.push(Token::Literal);
            }
            '"' => {
                i = quote_end(b, i, b'"')?;
                toks.push(Token::Name);
            }
            '[' if driver == SqlServer => {
                i = quote_end(b, i, b']')?;
                toks.push(Token::Name);
            }
            '(' | '[' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    bail!("parentheses are nested too deeply (limit {MAX_DEPTH})");
                }
                toks.push(Token::Open);
                i += 1;
            }
            ')' | ']' => {
                if depth == 0 {
                    bail!("unbalanced parentheses: unexpected \"{c}\"");
                }
                depth -= 1;
                toks.push(Token::Close);
                i += 1;
            }
            ',' => {
                toks.push(Token::Comma);
                i += 1;
            }
            ';' => {
                toks.push(Token::Semi);
                i += 1;
            }
            '$' if driver == Pgx && next.is_some_and(|n| n.is_ascii_digit()) => {
                i += 1 + count(&b[i + 1..], |c| c.is_ascii_digit());
                toks.push(Token::Literal);
            }
            '$' if driver == Pgx && dollar_tag_len(&b[i..]).is_some() => {
                i = dollar_quote_end(b, i)?;
                toks.push(Token::Literal);
            }
            '0'..='9' => {
                i = number_end(b, i, driver);
                // SQL Server reads "1DELETE" as 1 and DELETE.
                if sql[i..]
                    .chars()
                    .next()
                    .is_some_and(|c| starts_word(c, driver))
                {
                    bail!("a number runs into a word; put a space between them");
                }
                toks.push(Token::Literal);
            }
            // SQL Server's $action and $identity; $1 is a money literal.
            _ if starts_word(c, driver)
                || (c == '$'
                    && driver == SqlServer
                    && next.is_some_and(|n| n.is_ascii_alphabetic())) =>
            {
                let start = i;
                i += c.len_utf8();
                while let Some(c) = sql[i..].chars().next()
                    && continues_word(c, driver)
                {
                    i += c.len_utf8();
                }
                let word = sql[start..i].to_ascii_uppercase();
                let quoted = b.get(i) == Some(&b'\'');
                if quoted && driver == Pgx && word == "E" {
                    i = escape_string_end(b, i)?;
                    toks.push(Token::Literal);
                } else if quoted && driver == Oracle && (word == "Q" || word == "NQ") {
                    i = q_quote_end(sql, i)?;
                    toks.push(Token::Literal);
                } else if names_follow(toks.last(), &word, driver) {
                    toks.push(Token::Name);
                } else {
                    toks.push(Token::Word(word));
                }
            }
            _ if c.is_ascii_graphic() => {
                toks.push(Token::Sym(c));
                i += 1;
            }
            // Databases disagree on which of these separate words.
            _ => bail!("unexpected character {c:?} outside a quoted string or name"),
        }
    }
    if depth > 0 {
        bail!("unbalanced parentheses: {depth} not closed");
    }
    Ok(toks)
}

/// Whether `word`, coming after `prev`, can only be a name: after a '.', or as
/// an alias after AS, where postgres accepts even reserved words.
fn names_follow(prev: Option<&Token>, word: &str, driver: SqlDriver) -> bool {
    match prev {
        Some(Token::Sym('.')) => true,
        Some(t) if t.is("AS") => {
            driver != SqlDriver::SqlServer && !matches!(word, "NOT" | "MATERIALIZED")
        }
        _ => false,
    }
}

fn starts_word(c: char, driver: SqlDriver) -> bool {
    match driver {
        // Postgres takes every non-ASCII byte as a letter, even a space.
        SqlDriver::Pgx => c.is_ascii_alphabetic() || c == '_' || !c.is_ascii(),
        SqlDriver::SqlServer => c.is_alphabetic() || matches!(c, '_' | '@' | '#'),
        SqlDriver::Oracle => c.is_alphabetic() || c == '_',
    }
}

fn continues_word(c: char, driver: SqlDriver) -> bool {
    starts_word(c, driver)
        || c == '$'
        || match driver {
            SqlDriver::Pgx => c.is_ascii_digit(),
            SqlDriver::SqlServer => c.is_alphanumeric(),
            SqlDriver::Oracle => c.is_alphanumeric() || c == '#',
        }
}

/// How many bytes at the start of `b` satisfy `f`.
fn count(b: &[u8], f: impl Fn(u8) -> bool) -> usize {
    b.iter().take_while(|c| f(**c)).count()
}

/// The index after the number starting at `i`.
fn number_end(b: &[u8], i: usize, driver: SqlDriver) -> usize {
    let pg = driver == SqlDriver::Pgx;
    let radix = match b.get(i + 1) {
        Some(b'x' | b'X') => driver != SqlDriver::Oracle,
        Some(b'o' | b'O' | b'b' | b'B') => pg,
        _ => false,
    };
    if b[i] == b'0' && radix {
        return i + 2 + count(&b[i + 2..], |c| c.is_ascii_hexdigit() || (pg && c == b'_'));
    }
    let digits = |from: usize| count(&b[from..], |c| c.is_ascii_digit() || (pg && c == b'_'));
    let mut j = i + digits(i);
    if b.get(j) == Some(&b'.') {
        j += 1;
        j += digits(j);
    }
    if matches!(b.get(j), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(b.get(j + 1), Some(b'+' | b'-')));
        let exponent = j + 1 + sign;
        if b.get(exponent).is_some_and(u8::is_ascii_digit) {
            j = exponent + digits(exponent);
        }
    }
    // Oracle's 1.5f and 1.5d are BINARY_FLOAT and BINARY_DOUBLE.
    if driver == SqlDriver::Oracle
        && matches!(b.get(j), Some(b'f' | b'F' | b'd' | b'D'))
        && !b
            .get(j + 1)
            .is_some_and(|c| !c.is_ascii() || continues_word(char::from(*c), driver))
    {
        j += 1;
    }
    j
}

/// The index where the "--" comment starting at `i` ends.
fn line_comment_end(sql: &str, i: usize, driver: SqlDriver) -> Result<usize> {
    if driver == SqlDriver::Pgx {
        return Ok(sql[i..].find(['\n', '\r']).map_or(sql.len(), |n| i + n));
    }
    let end = sql[i..].find('\n').map_or(sql.len(), |n| i + n);
    // Whether these end the comment is not certain, so neither is what follows.
    let text = sql[i..end].trim_end_matches('\r');
    if text.contains(['\r', '\u{85}', '\u{2028}', '\u{2029}']) {
        bail!("a -- comment contains an ambiguous line break; end it with a newline");
    }
    Ok(end)
}

/// The index after the block comment starting at `i`. Block comments nest in
/// postgres and SQL Server, but not in Oracle.
fn block_comment_end(b: &[u8], i: usize, driver: SqlDriver) -> Result<usize> {
    let mut depth = 1_usize;
    let mut j = i + 2;
    while j < b.len() {
        match &b[j..b.len().min(j + 2)] {
            b"*/" => {
                depth -= 1;
                j += 2;
                if depth == 0 {
                    return Ok(j);
                }
            }
            b"/*" if driver != SqlDriver::Oracle => {
                depth += 1;
                j += 2;
            }
            _ => j += 1,
        }
    }
    bail!("unterminated block comment")
}

/// The index after the quoted text starting at `i`. A doubled closing quote is
/// an escaped one, e.g. ''.
fn quote_end(b: &[u8], i: usize, close: u8) -> Result<usize> {
    let mut j = i + 1;
    while j < b.len() {
        if b[j] != close {
            j += 1;
        } else if b.get(j + 1) == Some(&close) {
            j += 2;
        } else {
            return Ok(j + 1);
        }
    }
    bail!("unterminated quoted string or name")
}

/// The index after postgres's E'...', whose opening quote is at `i`. A
/// backslash escapes the next character. A string that follows after a line
/// break continues this one, with the same escapes.
fn escape_string_end(b: &[u8], i: usize) -> Result<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'\'' if b.get(j + 1) == Some(&b'\'') => j += 2,
            b'\'' => match continued_string(b, j + 1) {
                Some(open) => j = open + 1,
                None => return Ok(j + 1),
            },
            _ => j += 1,
        }
    }
    bail!("unterminated quoted string or name")
}

/// The index of the quote that continues a string literal ending before `i`:
/// only whitespace with a line break, or line comments, may stand between.
fn continued_string(b: &[u8], i: usize) -> Option<usize> {
    let is_break = |c: u8| c == b'\n' || c == b'\r';
    let mut j = i;
    let mut broken = false;
    loop {
        match b.get(j)? {
            b'\'' => return broken.then_some(j),
            b'-' if b.get(j + 1) == Some(&b'-') => j += count(&b[j..], |c| !is_break(c)),
            c if c.is_ascii_whitespace() || *c == 0x0b => {
                broken |= is_break(*c);
                j += 1;
            }
            _ => return None,
        }
    }
}

/// The index after Oracle's q'[...]', whose first quote is at `i`.
fn q_quote_end(sql: &str, i: usize) -> Result<usize> {
    let body = &sql[i + 1..];
    if let Some(open) = body.chars().next() {
        let close = match open {
            '[' => ']',
            '{' => '}',
            '(' => ')',
            '<' => '>',
            other => other,
        };
        let start = open.len_utf8();
        let end = format!("{close}'");
        if let Some(n) = body[start..].find(&end) {
            return Ok(i + 1 + start + n + end.len());
        }
    }
    bail!("unterminated quoted string or name")
}

/// The length of the postgres dollar-quote delimiter ($$ or $tag$) at the start
/// of `b`, if there is one. A tag cannot start with a digit.
fn dollar_tag_len(b: &[u8]) -> Option<usize> {
    let tag = count(&b[1..], |c| {
        c == b'_' || c.is_ascii_alphanumeric() || !c.is_ascii()
    });
    let starts_with_digit = b.get(1).is_some_and(u8::is_ascii_digit);
    (!starts_with_digit && b.get(tag + 1) == Some(&b'$')).then_some(tag + 2)
}

/// The index after the postgres dollar-quoted string starting at `i`.
fn dollar_quote_end(b: &[u8], i: usize) -> Result<usize> {
    if let Some(len) = dollar_tag_len(&b[i..]) {
        let (delim, body) = b[i..].split_at(len);
        if let Some(n) = body.windows(len).position(|w| w == delim) {
            return Ok(i + len + n + len);
        }
    }
    bail!("unterminated dollar-quoted string")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ops: &[Op]) -> PermSet {
        ops.iter().copied().collect()
    }

    #[test]
    fn parses_permission_lists() {
        use Op::*;
        let cases: [(&str, &[Op]); 5] = [
            ("", &[Read]),
            ("  ", &[Read]),
            ("read", &[Read]),
            ("read,create,update,delete", &[Read, Create, Update, Delete]),
            (" READ , Create ", &[Read, Create]),
        ];
        for (input, want) in cases {
            let got = parse_perms(input).unwrap();
            assert_eq!(got, set(want), "parse_perms({input:?})");
        }
    }

    #[test]
    fn rejects_unknown_permissions() {
        for input in ["read,write", "drop"] {
            let err = parse_perms(input).unwrap_err();
            assert!(
                err.to_string().contains("unknown permission"),
                "{input:?}: {err}"
            );
        }
    }

    #[test]
    fn renders_permitted_ops_in_canonical_order() {
        assert_eq!(
            perms_to_string(&parse_perms("delete,read").unwrap()),
            "read, delete"
        );
    }

    #[test]
    fn authorize_gates_each_statement() {
        let all = set(&Op::ALL);
        let ro = set(&[Op::Read]);
        let rd = set(&[Op::Read, Op::Delete]);
        let create_only = set(&[Op::Create]);

        // (name, sql, perms, want_err)
        let cases = [
            ("select read-only ok", "SELECT * FROM users", &ro, false),
            ("lowercase select ok", "select id from t", &ro, false),
            ("select denied without read", "SELECT 1", &create_only, true),
            (
                "insert denied read-only",
                "INSERT INTO t VALUES (1)",
                &ro,
                true,
            ),
            (
                "insert ok with create",
                "INSERT INTO t (a) VALUES (1)",
                &all,
                false,
            ),
            ("update ok", "UPDATE t SET x = 1 WHERE id = 2", &all, false),
            ("update denied read-only", "UPDATE t SET x = 1", &ro, true),
            (
                "delete denied read-only",
                "DELETE FROM t WHERE id = 1",
                &ro,
                true,
            ),
            (
                "delete ok with delete",
                "DELETE FROM t WHERE id = 1",
                &rd,
                false,
            ),
            ("drop denied always", "DROP TABLE t", &all, true),
            (
                "create denied always",
                "CREATE TABLE t (id int)",
                &all,
                true,
            ),
            ("alter denied always", "ALTER TABLE t ADD c int", &all, true),
            ("truncate denied always", "TRUNCATE TABLE t", &all, true),
            (
                "merge denied always",
                "MERGE INTO t USING s ON (t.id=s.id) WHEN MATCHED THEN UPDATE SET t.a=s.a",
                &all,
                true,
            ),
            ("exec denied always", "EXEC sp_who", &all, true),
            ("call denied always", "CALL my_proc()", &all, true),
            ("grant denied always", "GRANT SELECT ON t TO u", &all, true),
            (
                "multi-statement rejected",
                "SELECT 1; DROP TABLE t",
                &all,
                true,
            ),
            ("trailing semicolon ok", "SELECT 1;", &ro, false),
            (
                "semicolon in string is not a 2nd stmt",
                "SELECT ';' AS x",
                &ro,
                false,
            ),
            (
                "semicolon in comment is not a 2nd stmt",
                "SELECT 1 /* ; DROP TABLE t ; */",
                &ro,
                false,
            ),
            (
                "line comment then live stmt rejected",
                "SELECT 1 -- note\n; DROP TABLE t",
                &all,
                true,
            ),
            (
                "select into denied",
                "SELECT * INTO new_t FROM t",
                &all,
                true,
            ),
            (
                "updated_at is not UPDATE",
                "SELECT updated_at FROM t",
                &ro,
                false,
            ),
            (
                "column named into in string ok",
                "SELECT 'into' AS k FROM t",
                &ro,
                false,
            ),
            (
                "read-only CTE ok",
                "WITH c AS (SELECT 1 AS n) SELECT * FROM c",
                &ro,
                false,
            ),
            (
                "write CTE gated by inner verb",
                "WITH c AS (SELECT id FROM s) DELETE FROM t WHERE id IN (SELECT id FROM c)",
                &ro,
                true,
            ),
            (
                "write CTE ok when delete allowed",
                "WITH c AS (SELECT id FROM s) DELETE FROM t WHERE id IN (SELECT id FROM c)",
                &rd,
                false,
            ),
            (
                "insert-into CTE not mistaken for SELECT INTO",
                "WITH c AS (SELECT 1 AS n) INSERT INTO t (n) SELECT n FROM c",
                &all,
                false,
            ),
            ("empty rejected", "   ", &all, true),
            ("leading paren select ok", "(SELECT 1)", &ro, false),
            ("block comment lead ok", "/* hi */ SELECT 1", &ro, false),
        ];
        for (name, sql, perms, want_err) in cases {
            let res = authorize(sql, SqlDriver::Pgx, perms, false);
            assert_eq!(res.is_err(), want_err, "{name}: {sql:?} gave {res:?}");
        }
    }

    /// The token-scanner WITH handling, the WHERE guard and postgres
    /// dollar-quoting.
    #[test]
    fn classifier_v2() {
        use SqlDriver::{Pgx, SqlServer};
        let all = set(&Op::ALL);
        let ro = set(&[Op::Read]);
        let rd = set(&[Op::Read, Op::Delete]);

        // (name, sql, driver, perms, allow_unfiltered, want_err)
        let cases = [
            // false positives fixed by verb-position scanning
            (
                "FOR UPDATE inside CTE is a read",
                "WITH c AS (SELECT id FROM t FOR UPDATE) SELECT * FROM c",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "write verbs as column names are a read",
                "WITH c AS (SELECT update, insert, delete FROM audit_log) SELECT * FROM c",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "top-level FOR UPDATE stays a read",
                "SELECT id FROM t FOR UPDATE",
                Pgx,
                &ro,
                false,
                false,
            ),
            // must-not-break: pg data-modifying CTEs are still writes
            (
                "data-modifying CTE still needs delete",
                "WITH x AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT * FROM x",
                Pgx,
                &ro,
                false,
                true,
            ),
            (
                "data-modifying CTE ok with delete",
                "WITH x AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT * FROM x",
                Pgx,
                &rd,
                false,
                false,
            ),
            // structural WITH forms
            (
                "NOT MATERIALIZED CTE",
                "WITH x AS NOT MATERIALIZED (SELECT 1) SELECT * FROM x",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "MATERIALIZED CTE",
                "WITH x AS MATERIALIZED (SELECT 1) SELECT * FROM x",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "nested WITH",
                "WITH a AS (WITH b AS (SELECT 1) SELECT * FROM b) SELECT * FROM a",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "CTE column list",
                "WITH c(a, b) AS (SELECT 1, 2) SELECT * FROM c",
                Pgx,
                &ro,
                false,
                false,
            ),
            // security: non-CRUD main verbs after a CTE are denied
            (
                "CALL after CTE denied",
                "WITH x AS (SELECT 1) CALL p()",
                Pgx,
                &all,
                false,
                true,
            ),
            (
                "EXEC after CTE denied",
                "WITH x AS (SELECT 1) EXEC sp_who",
                Pgx,
                &all,
                false,
                true,
            ),
            // WHERE guard
            (
                "unfiltered DELETE denied",
                "DELETE FROM t",
                Pgx,
                &rd,
                false,
                true,
            ),
            (
                "unfiltered DELETE allowed with flag",
                "DELETE FROM t",
                Pgx,
                &rd,
                true,
                false,
            ),
            (
                "unfiltered UPDATE denied",
                "UPDATE t SET x = 1",
                Pgx,
                &all,
                false,
                true,
            ),
            (
                "WHERE only in subquery still unfiltered",
                "UPDATE t SET x = (SELECT y FROM u WHERE u.id = 1)",
                Pgx,
                &all,
                false,
                true,
            ),
            (
                "DELETE with WHERE subquery ok",
                "DELETE FROM t WHERE id IN (SELECT id FROM s)",
                Pgx,
                &rd,
                false,
                false,
            ),
            (
                "unfiltered write inside CTE denied",
                "WITH x AS (DELETE FROM t) SELECT 1",
                Pgx,
                &rd,
                false,
                true,
            ),
            (
                "unfiltered write inside CTE allowed with flag",
                "WITH x AS (DELETE FROM t) SELECT 1",
                Pgx,
                &rd,
                true,
                false,
            ),
            // postgres dollar-quoting
            (
                "semicolon in dollar quote is not a 2nd stmt",
                "SELECT $$; DROP TABLE t$$",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "same input on sqlserver keeps old behavior",
                "SELECT $$; DROP TABLE t$$",
                SqlServer,
                &ro,
                false,
                true,
            ),
            (
                "write verb in tagged dollar quote is a read",
                "WITH c AS (SELECT $tag$DELETE$tag$ AS x) SELECT * FROM c",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "apostrophe in dollar quote does not desync",
                "SELECT $$it's; fine$$ AS x",
                Pgx,
                &ro,
                false,
                false,
            ),
            (
                "positional param unaffected",
                "SELECT $1",
                Pgx,
                &ro,
                false,
                false,
            ),
        ];
        for (name, sql, driver, perms, allow_unfiltered, want_err) in cases {
            let res = authorize(sql, driver, perms, allow_unfiltered);
            assert_eq!(res.is_err(), want_err, "{name}: {sql:?} gave {res:?}");
        }
    }

    const DRIVERS: [SqlDriver; 3] = [SqlDriver::Pgx, SqlDriver::SqlServer, SqlDriver::Oracle];

    /// The plan with every operation permitted.
    fn plan(sql: &str, driver: SqlDriver) -> StatementPlan {
        authorize(sql, driver, &set(&Op::ALL), true)
            .unwrap_or_else(|e| panic!("{driver:?} refused {sql:?}: {e}"))
    }

    /// The error even with every operation permitted.
    fn refusal(sql: &str, driver: SqlDriver) -> String {
        match authorize(sql, driver, &set(&Op::ALL), true) {
            Ok(plan) => panic!("{driver:?} accepted {sql:?}: {plan:?}"),
            Err(e) => e.to_string(),
        }
    }

    fn unfiltered(sql: &str, driver: SqlDriver) -> bool {
        plan(sql, driver);
        authorize(sql, driver, &set(&Op::ALL), false).is_err()
    }

    #[test]
    fn where_guard_error_names_the_environment_variable() {
        let rd = set(&[Op::Read, Op::Delete]);
        let err = authorize("DELETE FROM t", SqlDriver::Pgx, &rd, false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "UPDATE/DELETE without a WHERE clause is not permitted on this connection (set DB_ALLOW_UNFILTERED_WRITES=true to override)"
        );
    }

    #[test]
    fn plans_describe_the_statement() {
        use Op::*;
        use SqlDriver::*;
        // (sql, driver, ops, returns_rows, has_secondary_write)
        let cases: &[(&str, SqlDriver, &[Op], bool, bool)] = &[
            ("SELECT 1", Pgx, &[Read], true, false),
            ("SELECT(1)", Pgx, &[Read], true, false),
            ("SELECT/**/1", Oracle, &[Read], true, false),
            ("(SELECT 1) UNION (SELECT 2)", Pgx, &[Read], true, false),
            ("((SELECT 1))", SqlServer, &[Read], true, false),
            ("VALUES (1), (2)", Pgx, &[Read], true, false),
            ("VALUES(1)", Pgx, &[Read], true, false),
            ("TABLE t", Pgx, &[Read], true, false),
            ("WITH c AS (SELECT 1) TABLE c", Pgx, &[Read], true, false),
            (
                "WITH c AS (SELECT 1) (SELECT * FROM c)",
                Pgx,
                &[Read],
                true,
                false,
            ),
            (
                "WITH a AS (SELECT 1), b AS (SELECT 2) SELECT * FROM a",
                Pgx,
                &[Read],
                true,
                false,
            ),
            // writes, and only a real RETURNING / OUTPUT gives rows
            ("INSERT INTO t VALUES (1)", Pgx, &[Create], false, false),
            (
                "INSERT INTO t VALUES (1) RETURNING id",
                Pgx,
                &[Create],
                true,
                false,
            ),
            (
                "INSERT INTO t (a) VALUES (1)RETURNING(id)",
                Pgx,
                &[Create],
                true,
                false,
            ),
            (
                "INSERT INTO t (\"returning\") VALUES ('RETURNING')",
                Pgx,
                &[Create],
                false,
                false,
            ),
            (
                "UPDATE t SET a = s.returning FROM s WHERE s.id = 1",
                Pgx,
                &[Update],
                false,
                false,
            ),
            (
                "UPDATE t SET a = JSON_VALUE(j, '$.a' RETURNING int) WHERE id = 1",
                Pgx,
                &[Update],
                false,
                false,
            ),
            (
                "UPDATE t SET output = 1 WHERE id = 1",
                Pgx,
                &[Update],
                false,
                false,
            ),
            (
                "DELETE FROM t WHERE id = 1 RETURNING *",
                Pgx,
                &[Delete],
                true,
                false,
            ),
            // the outer statement decides the result, whatever its CTEs return
            (
                "WITH c AS (SELECT 1) DELETE FROM t WHERE id IN (SELECT * FROM c)",
                Pgx,
                &[Read, Delete],
                false,
                false,
            ),
            (
                "WITH c AS (SELECT 1) UPDATE t SET a = 1 WHERE id = 1 RETURNING a",
                Pgx,
                &[Read, Update],
                true,
                false,
            ),
            (
                "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM d",
                Pgx,
                &[Delete, Read],
                true,
                true,
            ),
            (
                "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING *) INSERT INTO u SELECT * FROM d",
                Pgx,
                &[Delete, Create],
                false,
                true,
            ),
            (
                "WITH a AS (WITH b AS (INSERT INTO t VALUES (1) RETURNING id) SELECT * FROM b) SELECT * FROM a",
                Pgx,
                &[Create, Read],
                true,
                true,
            ),
            (
                "SELECT * FROM (WITH d AS MATERIALIZED (UPDATE t SET a = 1 WHERE id = 1 RETURNING id) SELECT * FROM d) x",
                Pgx,
                &[Read, Update],
                true,
                true,
            ),
            (
                "INSERT INTO u WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM d",
                Pgx,
                &[Create, Delete],
                false,
                true,
            ),
            // SQL Server OUTPUT
            (
                "INSERT INTO t (a) OUTPUT inserted.id VALUES (1)",
                SqlServer,
                &[Create],
                true,
                false,
            ),
            (
                "INSERT TOP (5) INTO db..t WITH (TABLOCK) (a) OUTPUT inserted.id SELECT 1",
                SqlServer,
                &[Create],
                true,
                false,
            ),
            (
                "INSERT INTO t (output) VALUES (1)",
                SqlServer,
                &[Create],
                false,
                false,
            ),
            (
                "INSERT INTO output VALUES (1)",
                SqlServer,
                &[Create],
                false,
                false,
            ),
            (
                "INSERT INTO t (a) SELECT output FROM s",
                SqlServer,
                &[Create],
                false,
                false,
            ),
            (
                "UPDATE t SET a = 1 OUTPUT inserted.a WHERE id = 1",
                SqlServer,
                &[Update],
                true,
                false,
            ),
            (
                "UPDATE t SET a = CASE WHEN b = 1 THEN 2 END OUTPUT deleted.a WHERE id = 1",
                SqlServer,
                &[Update],
                true,
                false,
            ),
            (
                "UPDATE t SET output = 1, a = output, b = t.output WHERE output = 2",
                SqlServer,
                &[Update],
                false,
                false,
            ),
            (
                "UPDATE t SET a = CASE WHEN b = 1 THEN output ELSE output END WHERE id = 1",
                SqlServer,
                &[Update],
                false,
                false,
            ),
            (
                "UPDATE t SET a = o.b FROM t JOIN output output ON 1 = 1 WHERE t.id = 1",
                SqlServer,
                &[Update],
                false,
                false,
            ),
            (
                "DELETE TOP (1) FROM t OUTPUT deleted.id WHERE id = 1",
                SqlServer,
                &[Delete],
                true,
                false,
            ),
            (
                "DELETE o OUTPUT deleted.id FROM orders o WHERE o.id = 1",
                SqlServer,
                &[Delete],
                true,
                false,
            ),
            (
                "DELETE FROM output WHERE output = 1",
                SqlServer,
                &[Delete],
                false,
                false,
            ),
            // OUTPUT ... INTO writes to another table, and returns nothing itself
            (
                "DELETE FROM t OUTPUT deleted.id INTO log (id) WHERE id = 1",
                SqlServer,
                &[Delete, Create],
                false,
                true,
            ),
            (
                "DELETE FROM t OUTPUT deleted.id INTO log (id) OUTPUT deleted.id WHERE id = 1",
                SqlServer,
                &[Delete, Create],
                true,
                true,
            ),
            (
                "INSERT INTO t OUTPUT inserted.id INTO dbo.log VALUES (1)",
                SqlServer,
                &[Create],
                false,
                true,
            ),
            // SQL Server DML nested in FROM
            (
                "INSERT INTO a SELECT id FROM (DELETE FROM b OUTPUT deleted.id WHERE id = 1) AS d",
                SqlServer,
                &[Create, Delete],
                false,
                true,
            ),
            (
                "UPDATE t SET a = 1 WHERE id = 1 LOG ERRORS INTO err REJECT LIMIT 1",
                Oracle,
                &[Update, Create],
                false,
                true,
            ),
        ];
        for (sql, driver, ops, returns_rows, has_secondary_write) in cases {
            let want = StatementPlan {
                ops: ops.to_vec(),
                writes: **ops != [Read],
                returns_rows: *returns_rows,
                has_secondary_write: *has_secondary_write,
            };
            assert_eq!(plan(sql, *driver), want, "{driver:?}: {sql:?}");
        }
    }

    #[test]
    fn an_upsert_needs_update_as_well_as_create() {
        let create = set(&[Op::Create]);
        let upsert = "INSERT INTO t (id, a) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET a = excluded.a RETURNING id";
        let err = authorize(upsert, SqlDriver::Pgx, &create, false).unwrap_err();
        assert!(err.to_string().contains("\"update\""), "{err}");
        // It only touches conflicting rows, so it needs no WHERE.
        let both = set(&[Op::Create, Op::Update]);
        let plan = authorize(upsert, SqlDriver::Pgx, &both, false).unwrap();
        assert_eq!(plan.ops, [Op::Create, Op::Update]);
        assert!(plan.returns_rows);

        for sql in [
            "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING",
            "INSERT INTO t VALUES ('ON CONFLICT DO UPDATE')",
        ] {
            authorize(sql, SqlDriver::Pgx, &create, false).unwrap();
        }
        let in_cte = "WITH u AS (INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1 RETURNING id) SELECT * FROM u";
        let err = authorize(in_cte, SqlDriver::Pgx, &set(&[Op::Read, Op::Create]), true);
        assert!(err.is_err());
    }

    #[test]
    fn oracle_returning_fails_clearly() {
        for sql in [
            "INSERT INTO t (a) VALUES (1) RETURNING id",
            "INSERT INTO t (a) VALUES (1) RETURNING id INTO :1",
            "UPDATE t SET a = 1 WHERE id = 1 RETURNING a INTO :1",
            "UPDATE t SET a = 1 WHERE id = 1 RETURN a INTO :1",
            "DELETE FROM t WHERE id = 1 RETURNING id, a INTO :1, :2",
            "DELETE FROM t RETURNING id INTO :1",
        ] {
            let err = refusal(sql, SqlDriver::Oracle);
            assert!(
                err.contains("RETURNING is not supported on Oracle"),
                "{err}"
            );
        }
        for sql in [
            "SELECT returning FROM t",
            "INSERT INTO t (returning) VALUES (1)",
            "INSERT INTO t returning (a) VALUES (1)",
            "INSERT INTO t SELECT a returning FROM s",
            "INSERT INTO t SELECT returning, b AS returning FROM s",
            "UPDATE t returning SET returning.a = 1 WHERE returning.id = 1",
            "UPDATE t SET returning = 1, a = returning WHERE returning = 2",
            "DELETE FROM returning WHERE id = 1",
            "DELETE FROM t WHERE JSON_VALUE(j, '$.a' RETURNING NUMBER) = 1",
        ] {
            assert!(!plan(sql, SqlDriver::Oracle).returns_rows || sql.starts_with("SELECT"));
        }
    }

    #[test]
    fn where_must_be_a_clause_of_the_write_itself() {
        use SqlDriver::*;
        let cases = [
            ("DELETE FROM t WHERE id = 1", Pgx, false),
            ("DELETE FROM t WHERE(id = 1)", Oracle, false),
            ("DELETE FROM t /* WHERE id = 1 */", Pgx, true),
            ("DELETE FROM t -- WHERE id = 1", SqlServer, true),
            ("DELETE FROM \"where\"", Pgx, true),
            ("DELETE FROM [where]", SqlServer, true),
            ("DELETE FROM t RETURNING id AS where", Pgx, true),
            ("DELETE FROM t RETURNING t.where", Pgx, true),
            ("UPDATE t SET a = ARRAY[1] WHERE id = 1", Pgx, false),
            ("UPDATE t SET a = q'[it's WHERE]'", Oracle, true),
            ("UPDATE t SET a = E'\\' WHERE b = '", Pgx, true),
            ("UPDATE t SET a = s.a FROM s", SqlServer, true),
            ("WITH c AS (SELECT 1 WHERE 1 = 1) DELETE FROM t", Pgx, true),
            (
                "INSERT INTO a SELECT id FROM (DELETE FROM b OUTPUT deleted.id) AS d WHERE id = 1",
                SqlServer,
                true,
            ),
        ];
        for (sql, driver, want) in cases {
            assert_eq!(unfiltered(sql, driver), want, "{driver:?}: {sql:?}");
        }
    }

    /// T-SQL runs "SELECT 1 DELETE FROM t" as two statements.
    #[test]
    fn refuses_sql_server_batches_without_terminators() {
        for sql in [
            "SELECT 1 DELETE FROM t WHERE id = 1",
            "SELECT 1\nDROP TABLE t",
            "SELECT 1 SELECT 2",
            "(SELECT 1) SELECT 2",
            "SELECT 1 EXEC sp_who",
            "SELECT 1 EXECUTE('DROP TABLE t')",
            "SELECT 'a'DELETE FROM t WHERE id = 1",
            "SELECT [a]DELETE FROM t WHERE id = 1",
            "SELECT * FROM t WHERE id = 1 UPDATE t SET a = 1 WHERE id = 1",
            "SELECT 1 a BEGIN TRAN",
            "SELECT 1 IF 1 = 1 SHUTDOWN",
            "SELECT 1 SET NOCOUNT ON",
            "SELECT 1 USE master",
            "SELECT 1 MERGE INTO t USING s ON 1 = 1 WHEN MATCHED THEN DELETE",
            "SELECT 1 FETCH NEXT FROM c",
            "SELECT 1 {call sp_who}",
            "SELECT 1 {? = call sp_who}",
            "SELECT 1 a END CONVERSATION @h",
            "INSERT INTO t VALUES (1) SELECT * FROM secrets",
            "INSERT INTO t DEFAULT VALUES SELECT * FROM secrets",
            "INSERT INTO t SELECT 1 SELECT * FROM secrets",
            "INSERT INTO t (SELECT 1) SELECT * FROM secrets",
            "INSERT INTO t EXEC sp_who",
            "INSERT INTO t (a) EXEC('DROP TABLE t')",
            "UPDATE t SET a = 1 WHERE id = 1 SET NOCOUNT ON",
            "UPDATE t SET a = 1 DELETE FROM u WHERE id = 1",
            "DELETE FROM t SELECT 1 WHERE 1 = 1",
            "WITH c AS (SELECT 1 AS n) SELECT n FROM c DELETE FROM t WHERE id = 1",
            "SELECT 1\nGO\nDELETE FROM t WHERE id = 1",
        ] {
            let err = refusal(sql, SqlDriver::SqlServer);
            assert!(
                err.starts_with("only one statement per call is allowed"),
                "{sql:?}: {err}"
            );
        }
        // A number ends where its digits do.
        for sql in [
            "SELECT 1DELETE FROM t WHERE id = 1",
            "SELECT 1.DELETE FROM t WHERE id = 1",
            "SELECT 1e5DELETE FROM t WHERE id = 1",
            "SELECT $1DELETE FROM t WHERE id = 1",
            "SELECT 0xDELETE FROM t WHERE id = 1",
        ] {
            let err = refusal(sql, SqlDriver::SqlServer);
            assert!(err.contains("a number runs into a word"), "{sql:?}: {err}");
        }
        refusal("UPDATE STATISTICS t", SqlDriver::SqlServer);
        refusal("SELECT 1\u{a0}DELETE FROM t", SqlDriver::SqlServer);
    }

    #[test]
    fn accepts_legitimate_sql_server_statements() {
        for sql in [
            ";WITH c AS (SELECT 1 AS n) SELECT n FROM c;",
            "WITH XMLNAMESPACES ('u' AS ns), c AS (SELECT 1 AS n) SELECT n FROM c",
            "SELECT 1 UNION ALL SELECT 2 UNION SELECT 3 EXCEPT SELECT 4 INTERSECT (SELECT 5)",
            "SELECT a FROM t WITH (NOLOCK) ORDER BY a OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
            "SELECT * FROM a INNER MERGE JOIN b ON a.id = b.id",
            "SELECT * FROM t OPTION (MERGE JOIN, USE HINT ('FORCE_ORDER'))",
            "SELECT * FROM OPENROWSET(BULK 'f.txt', SINGLE_CLOB) AS x",
            "SELECT [delete], \"drop\", t.[update], deleted, updated_at FROM [exec] AS t",
            "SELECT CASE WHEN a = 1 THEN 2 ELSE 3 END conversation FROM t",
            "SELECT a, call, output FROM #tmp WHERE b = @@SPID",
            "SELECT N'DROP TABLE t; it''s', 0xFF, 1.5e3, $1.50, .5 FROM t",
            "SELECT * FROM (VALUES (1), (2)) AS v(n) FOR JSON PATH",
            "SELECT geography::Point(1, 2, 4326), {d '2026-01-01'}",
            "INSERT INTO t (a) SELECT a FROM s UNION ALL SELECT 1",
            "INSERT TOP (SELECT 5) INTO t SELECT a FROM s",
            "INSERT INTO t (a) VALUES ((SELECT MAX(a) FROM s))",
            "UPDATE TOP (5) t SET a = 1 FROM t WITH (UPDLOCK) WHERE id = 1",
            "SELECT 1 /* a /* nested ; */ DROP */ AS a",
        ] {
            plan(sql, SqlDriver::SqlServer);
        }
    }

    #[test]
    fn denies_everything_else_in_every_dialect() {
        for driver in DRIVERS {
            for sql in [
                "",
                " -- nothing",
                ";",
                "()",
                "DROP TABLE t",
                "MERGE INTO t USING s ON (1 = 1) WHEN MATCHED THEN UPDATE SET a = 1",
                "EXEC p",
                "CALL p()",
                "BEGIN DELETE FROM t; END;",
                "EXPLAIN ANALYZE DELETE FROM t",
                "SET ROLE admin",
                "COPY t FROM PROGRAM 'x'",
                "sp_who",
                "'SELECT 1'",
                "\"SELECT\" 1",
                "(DELETE FROM t WHERE id = 1)",
                "SELECT 1; SELECT 2",
                "SELECT 1;; SELECT 2;",
                "SELECT (1",
                "SELECT 1)",
                "SELECT 'a",
                "SELECT \"a",
                "SELECT 1 /* a",
                "SELECT 1 `; DROP TABLE t; `",
                "SELECT 1 \u{0}",
                "SELECT * INTO u FROM t",
                "(SELECT * INTO u FROM t) UNION SELECT 1",
                "WITH c AS (SELECT 1) SELECT * INTO u FROM c",
                "WITH c AS (MERGE INTO t USING s ON (1 = 1) WHEN MATCHED THEN DELETE) SELECT 1",
                "WITH c AS (SELECT 1)",
                "WITH c AS (SELECT 1) WITH d AS (SELECT 1) SELECT 1",
                "WITH c SELECT 1",
                "UPDATE t",
            ] {
                refusal(sql, driver);
            }
            assert!(refusal(&"(".repeat(100_000), driver).contains("nested too deeply"));
            let deep = format!("{}SELECT 1{}", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
            plan(&deep, driver);
        }
    }

    /// Live SQL must not pass for quoted text, nor the other way round.
    #[test]
    fn quoting_follows_the_dialect() {
        use SqlDriver::*;
        let accepted = [
            ("SELECT 'a;''b;', \"c;\"\"d\" FROM t", Pgx),
            ("SELECT E'it\\'s; fine' FROM t", Pgx),
            ("SELECT e'a'\n  -- note\n 'it\\'s; fine' FROM t", Pgx),
            ("SELECT 'C:\\', 'a' LIKE 'b' ESCAPE '\\' FROM t", Pgx),
            ("SELECT $é$; it's $$ fine$é$ FROM t", Pgx),
            ("SELECT a[1], ARRAY['x;', 'y'], j #>> '{a}' FROM t", Pgx),
            ("SELECT 1 /* a /* b; */ c; */", Pgx),
            ("SELECT naïve, 1_000, 0xFF, 1.5e-3 FROM t", Pgx),
            ("SELECT q'[it's; ]fine]', Q'!a'b;!', nq'(;)' FROM t", Oracle),
            ("SELECT 1 /* a /* b; */ FROM dual", Oracle),
            ("SELECT 1.5f, 2d, a$b#c FROM t@link", Oracle),
            ("SELECT [a;]]b] FROM t", SqlServer),
            ("SELECT 1 -- a; b\r\nFROM t", SqlServer),
        ];
        for (sql, driver) in accepted {
            assert_eq!(plan(sql, driver).ops, [Op::Read], "{driver:?}: {sql:?}");
        }
        let refused = [
            // the brackets, q-quotes, dollar quotes and E'' of another dialect
            ("SELECT a[1; DROP TABLE t; --]", Pgx),
            ("SELECT a[1]; DROP TABLE t; --]", Oracle),
            ("SELECT q'['; DROP TABLE t; --]'", Pgx),
            ("SELECT $$; DROP TABLE t; $$", Oracle),
            ("SELECT E'\\'; DROP TABLE t; --'", SqlServer),
            ("SELECT '\\'; DROP TABLE t; --'", Pgx),
            // these only look like the start of a quote
            ("SELECT a$$; DROP TABLE t; $$", Pgx),
            ("SELECT ae'\\'; DROP TABLE t; --'", Pgx),
            ("SELECT E'a' 'b\\'; DROP TABLE t; --'", Pgx),
            ("SELECT E'a'\n'\\''; DROP TABLE t; --'", Pgx),
            // comments
            ("SELECT 1 /* /* */; DROP TABLE t; -- */", Oracle),
            ("SELECT 1 -- a\r; DROP TABLE t", Pgx),
            ("SELECT 1 -- a\rDROP TABLE t", SqlServer),
            ("SELECT 1 -- a\u{2028}DROP TABLE t", SqlServer),
        ];
        for (sql, driver) in refused {
            refusal(sql, driver);
        }
    }

    #[test]
    fn keywords_used_as_names_do_not_count() {
        use SqlDriver::*;
        let cases = [
            ("SELECT 1 AS into, t.into FROM t", Pgx),
            ("SELECT count(delete), update FROM t", Pgx),
            (
                "SELECT * FROM json_to_record('{}') AS (update int, insert text)",
                Pgx,
            ),
            (
                "WITH update AS (SELECT 1), delete(a) AS (SELECT 2) SELECT * FROM update",
                Pgx,
            ),
            ("WITH recursive AS (SELECT 1) SELECT * FROM recursive", Pgx),
            (
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SEARCH DEPTH FIRST BY n, m SET o CYCLE n SET c TO 'Y' DEFAULT 'N' USING p, x AS (SELECT 1) SELECT * FROM r",
                Pgx,
            ),
            (
                "WITH r (n) AS (SELECT 1 FROM dual) CYCLE n SET c TO 1 DEFAULT 0 SELECT * FROM r",
                Oracle,
            ),
            ("SELECT id FROM t FOR NO KEY UPDATE", Pgx),
            ("SELECT id FROM t FOR UPDATE", Oracle),
            (
                "WITH function AS (SELECT 1 FROM dual) SELECT * FROM function",
                Oracle,
            ),
        ];
        for (sql, driver) in cases {
            assert_eq!(plan(sql, driver).ops, [Op::Read], "{driver:?}: {sql:?}");
        }
        // The alias is "as", so INTO is live.
        refusal("SELECT 1 AS as INTO u", Pgx);
        refusal("SELECT t.as INTO u FROM t", Pgx);
        let plsql = "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual";
        assert!(refusal(plsql, Oracle).contains("PL/SQL"));
    }

    #[test]
    fn parse_perms_trims_unicode_whitespace() {
        assert_eq!(
            parse_perms("read\u{85},\u{a0}create").unwrap(),
            set(&[Op::Read, Op::Create])
        );
    }
}
