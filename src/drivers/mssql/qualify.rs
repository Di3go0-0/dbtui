//! Pointing a batch at a schema.
//!
//! A SQL Server session has no default schema to set: unqualified names
//! resolve through the login's own, a property of the user. A script aimed at
//! a schema therefore gets its unqualified object names qualified before it is
//! sent. Only names that stand where an object is expected, and that exist in
//! the schema (or are being created), are touched, and nothing moves to
//! another line, so the server's error lines still match the editor.

use std::collections::HashSet;

use crate::core::models::DatabaseType;
use crate::drivers::mssql::ddl::bracket;
use crate::drivers::statement::skip_opaque;
use crate::sql_engine::tokenizer::is_sql_keyword;

/// What unqualified names may stand for, in lower case.
pub(super) struct SchemaNames {
    pub(super) schema: String,
    /// Objects of the schema the script is aimed at.
    pub(super) inside: HashSet<String>,
    /// Objects an unqualified name reaches without help: those of the login's
    /// default schema and of `dbo`.
    pub(super) reachable: HashSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Word,
    /// `[name]` or `"name"`.
    Quoted,
    Symbol,
}

struct Token {
    kind: Kind,
    /// Words in upper case, quoted names without their quotes.
    text: String,
    start: usize,
}

/// How a name is being used.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// It must already exist.
    Existing,
    /// It may be what the statement creates.
    Created,
    /// Target of `UPDATE`/`DELETE`, where it may be an alias of the `FROM`.
    Target,
}

/// Qualify the unqualified names of one batch. Objects the batch creates are
/// added to `names`, for the batches after it.
pub(super) fn qualify_batch(sql: &str, names: &mut SchemaNames) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let tokens = tokenize(&chars);
    let uses = object_names(&tokens);
    let ctes = cte_names(&tokens);

    let mut inserts = Vec::new();
    for (at, usage) in uses {
        let token = &tokens[at];
        let name = token.text.to_lowercase();
        if name.starts_with(['#', '@']) || ctes.contains(&name) {
            continue;
        }
        let applies = match usage {
            Use::Existing => names.inside.contains(&name),
            Use::Target => names.inside.contains(&name) && !is_alias(&tokens, at, &name),
            Use::Created => names.inside.contains(&name) || !names.reachable.contains(&name),
        };
        if applies {
            inserts.push(token.start);
            names.inside.insert(name);
        }
    }
    inserts.sort_unstable();
    inserts.dedup();

    let prefix = format!("{}.", bracket(&names.schema));
    let mut out = String::with_capacity(sql.len() + inserts.len() * prefix.len());
    let mut next = inserts.into_iter().peekable();
    for (i, c) in chars.iter().enumerate() {
        if next.next_if_eq(&i).is_some() {
            out.push_str(&prefix);
        }
        out.push(*c);
    }
    out
}

fn tokenize(chars: &[char]) -> Vec<Token> {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        if let Some(end) = skip_opaque(DatabaseType::SqlServer, chars, i) {
            if matches!(chars[i], '[' | '"') {
                let inner = chars.get(i + 1..end.saturating_sub(1)).unwrap_or_default();
                tokens.push(Token {
                    kind: Kind::Quoted,
                    text: inner.iter().collect(),
                    start,
                });
            } else if chars[i] == '\'' {
                tokens.push(symbol('\'', start));
            }
            i = end;
        } else if is_word(chars[i]) {
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: Kind::Word,
                text: chars[start..i]
                    .iter()
                    .flat_map(|c| c.to_uppercase())
                    .collect(),
                start,
            });
        } else {
            if !chars[i].is_whitespace() {
                tokens.push(symbol(chars[i], start));
            }
            i += 1;
        }
    }
    tokens
}

fn symbol(c: char, start: usize) -> Token {
    Token {
        kind: Kind::Symbol,
        text: c.to_string(),
        start,
    }
}

fn word(tokens: &[Token], at: usize) -> Option<&str> {
    tokens
        .get(at)
        .filter(|t| t.kind == Kind::Word)
        .map(|t| t.text.as_str())
}

fn is_symbol(tokens: &[Token], at: usize, text: &str) -> bool {
    tokens
        .get(at)
        .is_some_and(|t| t.kind == Kind::Symbol && t.text == text)
}

/// Index of `at` when an unqualified name stands there.
fn unqualified(tokens: &[Token], at: usize) -> Option<usize> {
    let token = tokens.get(at)?;
    let is_name = token.kind != Kind::Symbol;
    (is_name && !is_symbol(tokens, at + 1, ".")).then_some(at)
}

/// Index just past the group opening at `at`, or `at` when none does.
fn skip_group(tokens: &[Token], at: usize) -> usize {
    if !is_symbol(tokens, at, "(") {
        return at;
    }
    let mut depth = 0usize;
    for i in at..tokens.len() {
        if is_symbol(tokens, i, "(") {
            depth += 1;
        } else if is_symbol(tokens, i, ")") {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
    }
    tokens.len()
}

/// Every unqualified name standing where an object is expected.
fn object_names(tokens: &[Token]) -> Vec<(usize, Use)> {
    let mut found = Vec::new();
    let mut i = 0;
    // `CREATE INDEX i ON table`: the next ON names an object.
    let mut on_names_object = false;
    while i < tokens.len() {
        let Some(keyword) = word(tokens, i) else {
            if is_symbol(tokens, i, ";") {
                on_names_object = false;
            }
            i += 1;
            continue;
        };
        // A name qualified by or qualifying another is not a keyword.
        if is_symbol(tokens, i + 1, ".") || (i > 0 && is_symbol(tokens, i - 1, ".")) {
            i += 1;
            continue;
        }
        let previous = i.checked_sub(1).and_then(|p| word(tokens, p));
        let mut name_at = |at: usize, usage: Use| {
            if let Some(at) = unqualified(tokens, at) {
                found.push((at, usage));
            }
        };
        match keyword {
            "FROM" => {
                if !matches!(previous, Some("NEXT" | "PRIOR" | "FIRST" | "LAST")) {
                    for at in from_list(tokens, i + 1) {
                        // `DELETE FROM o FROM orders o`
                        let usage = match previous {
                            Some("DELETE") => Use::Target,
                            _ => Use::Existing,
                        };
                        name_at(at, usage);
                    }
                }
            }
            "JOIN" | "APPLY" | "USING" | "REFERENCES" => name_at(i + 1, Use::Existing),
            "INTO" => match previous {
                Some("INSERT" | "MERGE") => name_at(i + 1, Use::Existing),
                // `SELECT ... INTO new_table`
                _ => name_at(i + 1, Use::Created),
            },
            "UPDATE" | "DELETE" | "MERGE" | "INSERT" => {
                let mut at = i + 1;
                if word(tokens, at) == Some("TOP") {
                    at = skip_group(tokens, at + 1);
                    if word(tokens, at) == Some("PERCENT") {
                        at += 1;
                    }
                }
                if !matches!(word(tokens, at), Some("FROM" | "INTO")) {
                    name_at(at, Use::Target);
                }
            }
            "TABLE" | "VIEW" | "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "SEQUENCE"
            | "SYNONYM"
                if matches!(previous, Some("CREATE" | "ALTER" | "DROP" | "TRUNCATE")) =>
            {
                let usage = match previous {
                    Some("CREATE") => Use::Created,
                    // `CREATE OR ALTER`
                    Some("ALTER") if i >= 2 && word(tokens, i - 2) == Some("OR") => Use::Created,
                    _ => Use::Existing,
                };
                let mut at = i + 1;
                if word(tokens, at) == Some("IF") {
                    at += 2;
                }
                name_at(at, usage);
                let is_drop = previous == Some("DROP");
                while is_drop && is_symbol(tokens, at + 1, ",") {
                    at += 2;
                    name_at(at, usage);
                }
                // Names inside a module resolve in the module's own schema,
                // and its text is stored: it is left as it was written.
                if usage == Use::Created && !matches!(keyword, "TABLE" | "SEQUENCE" | "SYNONYM") {
                    if keyword == "TRIGGER" && word(tokens, at + 1) == Some("ON") {
                        name_at(at + 2, Use::Existing);
                    }
                    return found;
                }
                if usage == Use::Existing && previous == Some("ALTER") && keyword != "TABLE" {
                    return found;
                }
            }
            "INDEX" | "STATISTICS" => {
                on_names_object = matches!(
                    previous,
                    Some("CREATE" | "ALTER" | "DROP" | "UNIQUE" | "CLUSTERED" | "NONCLUSTERED")
                );
            }
            "ON" if on_names_object => {
                on_names_object = false;
                name_at(i + 1, Use::Existing);
            }
            "EXEC" | "EXECUTE" => {
                // `EXEC @code = procedure`
                let at = if is_symbol(tokens, i + 2, "=") {
                    i + 3
                } else {
                    i + 1
                };
                if word(tokens, at) != Some("AS") {
                    name_at(at, Use::Existing);
                }
            }
            "FOR" if previous == Some("VALUE") => name_at(i + 1, Use::Existing),
            _ => {}
        }
        i += 1;
    }
    found
}

/// Where the comma-separated tables of a `FROM` start.
fn from_list(tokens: &[Token], start: usize) -> Vec<usize> {
    let mut starts = vec![start];
    let mut i = start;
    while i < tokens.len() {
        if is_symbol(tokens, i, "(") {
            i = skip_group(tokens, i);
            continue;
        }
        let ends = is_symbol(tokens, i, ")")
            || is_symbol(tokens, i, ";")
            || matches!(
                word(tokens, i),
                Some(
                    "WHERE"
                        | "GROUP"
                        | "ORDER"
                        | "HAVING"
                        | "UNION"
                        | "EXCEPT"
                        | "INTERSECT"
                        | "SELECT"
                        | "INSERT"
                        | "UPDATE"
                        | "DELETE"
                        | "SET"
                        | "OPTION"
                        | "FOR"
                        | "WHEN"
                )
            );
        if ends {
            break;
        }
        if is_symbol(tokens, i, ",") {
            starts.push(i + 1);
        }
        i += 1;
    }
    starts
}

/// Names a `WITH` clause defines: `name [(columns)] AS (`.
fn cte_names(tokens: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    for i in 0..tokens.len() {
        if tokens[i].kind == Kind::Symbol {
            continue;
        }
        let at = skip_group(tokens, i + 1);
        if word(tokens, at) == Some("AS") && is_symbol(tokens, at + 1, "(") {
            names.insert(tokens[i].text.to_lowercase());
        }
    }
    names
}

/// Whether the name at `target` is declared as a table alias elsewhere in the
/// batch: it follows another name, a group, or `AS`.
fn is_alias(tokens: &[Token], target: usize, name: &str) -> bool {
    tokens.windows(2).enumerate().any(|(i, pair)| {
        if i + 1 == target {
            return false;
        }
        let [before, token] = pair else { return false };
        if token.kind == Kind::Symbol || token.text.to_lowercase() != name {
            return false;
        }
        match before.kind {
            Kind::Quoted => true,
            Kind::Symbol => before.text == ")",
            Kind::Word => {
                before.text == "AS"
                    || !(is_sql_keyword(&before.text)
                        || matches!(before.text.as_str(), "TOP" | "PERCENT" | "APPLY" | "MERGE"))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> SchemaNames {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        SchemaNames {
            schema: "crm".to_string(),
            inside: set(&["clients", "orders", "order details", "report", "f", "seq"]),
            reachable: set(&["audit", "orders"]),
        }
    }

    fn qualified(sql: &str) -> String {
        qualify_batch(sql, &mut names())
    }

    #[test]
    fn objects_of_the_schema_are_qualified() {
        for (sql, expected) in [
            ("SELECT * FROM clients", "SELECT * FROM [crm].clients"),
            (
                "select c.id from Clients c join [Order Details] d on d.id = c.id",
                "select c.id from [crm].Clients c join [crm].[Order Details] d on d.id = c.id",
            ),
            (
                "SELECT * FROM clients c, orders AS o, audit WHERE c.id IN (1, 2)",
                "SELECT * FROM [crm].clients c, [crm].orders AS o, audit WHERE c.id IN (1, 2)",
            ),
            (
                "SELECT * FROM (SELECT id FROM clients) x, f(1, 2) y",
                "SELECT * FROM (SELECT id FROM [crm].clients) x, [crm].f(1, 2) y",
            ),
            (
                "INSERT INTO clients (id) SELECT id FROM orders",
                "INSERT INTO [crm].clients (id) SELECT id FROM [crm].orders",
            ),
            ("UPDATE clients SET a = 1", "UPDATE [crm].clients SET a = 1"),
            (
                "UPDATE TOP (5) clients SET a = 1",
                "UPDATE TOP (5) [crm].clients SET a = 1",
            ),
            ("DELETE FROM clients", "DELETE FROM [crm].clients"),
            (
                "MERGE INTO clients t USING orders s ON t.id = s.id WHEN MATCHED THEN DELETE;",
                "MERGE INTO [crm].clients t USING [crm].orders s ON t.id = s.id WHEN MATCHED THEN DELETE;",
            ),
            ("EXEC report 1", "EXEC [crm].report 1"),
            ("EXEC @r = report", "EXEC @r = [crm].report"),
            ("TRUNCATE TABLE clients", "TRUNCATE TABLE [crm].clients"),
            (
                "DROP TABLE IF EXISTS clients, orders",
                "DROP TABLE IF EXISTS [crm].clients, [crm].orders",
            ),
            (
                "CREATE UNIQUE INDEX i ON clients (id)",
                "CREATE UNIQUE INDEX i ON [crm].clients (id)",
            ),
            (
                "SELECT NEXT VALUE FOR seq",
                "SELECT NEXT VALUE FOR [crm].seq",
            ),
        ] {
            assert_eq!(qualified(sql), expected);
        }
    }

    #[test]
    fn what_is_created_goes_to_the_schema() {
        for (sql, expected) in [
            (
                "CREATE TABLE fresh (id int)",
                "CREATE TABLE [crm].fresh (id int)",
            ),
            (
                "SELECT * INTO copy FROM clients",
                "SELECT * INTO [crm].copy FROM [crm].clients",
            ),
            // The body is stored as written.
            (
                "CREATE OR ALTER PROCEDURE p AS SELECT * FROM clients",
                "CREATE OR ALTER PROCEDURE [crm].p AS SELECT * FROM clients",
            ),
            (
                "CREATE TRIGGER t ON clients AFTER INSERT AS SELECT 1 FROM orders",
                "CREATE TRIGGER [crm].t ON [crm].clients AFTER INSERT AS SELECT 1 FROM orders",
            ),
        ] {
            assert_eq!(qualified(sql), expected);
        }
        // And is found by the next batch.
        let mut names = names();
        qualify_batch("CREATE TABLE fresh (id int)", &mut names);
        assert_eq!(
            qualify_batch("SELECT * FROM fresh", &mut names),
            "SELECT * FROM [crm].fresh"
        );
    }

    #[test]
    fn everything_else_is_left_alone() {
        for sql in [
            "SELECT * FROM dbo.clients",
            "SELECT * FROM sales.dbo.clients",
            "SELECT * FROM audit",
            "SELECT clients, orders FROM audit",
            "SELECT 'FROM clients' -- FROM clients\nFROM audit /* JOIN clients */",
            "SELECT * FROM #clients",
            "SELECT * FROM @clients",
            "WITH clients AS (SELECT 1 a) SELECT * FROM clients",
            "WITH clients (a) AS (SELECT 1) SELECT * FROM clients",
            "FETCH NEXT FROM clients INTO @x",
            "SELECT a AS clients FROM audit ORDER BY clients",
            "EXEC sp_who",
            "EXEC ('SELECT 1')",
            "UPDATE o SET a = 1 FROM audit o",
            "IF UPDATE(clients) PRINT 'x'",
            "",
            "SELECT 'sin cerrar",
        ] {
            assert_eq!(qualified(sql), sql);
        }
        // The target is an alias; the table it stands for is qualified.
        assert_eq!(
            qualified("DELETE orders FROM clients orders"),
            "DELETE orders FROM [crm].clients orders"
        );
        assert_eq!(
            qualified("SELECT 'ñ'\nFROM clients"),
            "SELECT 'ñ'\nFROM [crm].clients"
        );
    }
}
