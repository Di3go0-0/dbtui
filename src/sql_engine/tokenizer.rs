//! Shared SQL tokenizer for completion and diagnostics engines.
//! Provides position-preserving tokenization of SQL text.
//!
//! Migrated from src/ui/sql_tokens.rs — that file now re-exports from here.

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TokenKind {
    Word,
    Whitespace,
    Dot,
    Comma,
    Other,
}

#[derive(Debug)]
pub struct Token<'a> {
    pub text: &'a str,
    pub kind: TokenKind,
    pub row: usize,
    pub col: usize,
}

/// Tokenize SQL lines, skipping line comments (`--`).
pub fn tokenize_sql<'a>(lines: &[&'a str]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();

    for (row, line) in lines.iter().enumerate() {
        // Skip line comments
        if let Some(pos) = line.find("--") {
            let effective = &line[..pos];
            tokenize_line(effective, row, &mut tokens);
            continue;
        }

        tokenize_line(line, row, &mut tokens);
    }

    tokens
}

fn tokenize_line<'a>(line: &'a str, row: usize, tokens: &mut Vec<Token<'a>>) {
    let bytes = line.as_bytes();
    let mut col = 0;

    while col < bytes.len() {
        let b = bytes[col];

        if b.is_ascii_whitespace() {
            let start = col;
            while col < bytes.len() && bytes[col].is_ascii_whitespace() {
                col += 1;
            }
            tokens.push(Token {
                text: &line[start..col],
                kind: TokenKind::Whitespace,
                row,
                col: start,
            });
        } else if b == b'.' {
            tokens.push(Token {
                text: ".",
                kind: TokenKind::Dot,
                row,
                col,
            });
            col += 1;
        } else if b == b',' {
            tokens.push(Token {
                text: ",",
                kind: TokenKind::Comma,
                row,
                col,
            });
            col += 1;
        } else if b == b'\'' {
            // Skip string literals
            let start = col;
            col += 1;
            while col < bytes.len() && bytes[col] != b'\'' {
                col += 1;
            }
            if col < bytes.len() {
                col += 1;
            }
            tokens.push(Token {
                text: &line[start..col],
                kind: TokenKind::Other,
                row,
                col: start,
            });
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            let start = col;
            while col < bytes.len() && (bytes[col].is_ascii_alphanumeric() || bytes[col] == b'_') {
                col += 1;
            }
            tokens.push(Token {
                text: &line[start..col],
                kind: TokenKind::Word,
                row,
                col: start,
            });
        } else {
            // `col` is a byte offset, so a non-ASCII character (an accented
            // alias, text inside a block comment) has to be taken whole —
            // slicing one byte out of it is not a char boundary.
            let len = line[col..].chars().next().map_or(1, char::len_utf8);
            tokens.push(Token {
                text: &line[col..col + len],
                kind: TokenKind::Other,
                row,
                col,
            });
            col += len;
        }
    }

    // Newline acts as whitespace between lines
    tokens.push(Token {
        text: " ",
        kind: TokenKind::Whitespace,
        row,
        col: line.len(),
    });
}

// ---------------------------------------------------------------------------
// Helpers for the SemanticAnalyzer
// ---------------------------------------------------------------------------

/// Extract the word prefix at cursor position. Returns (prefix, start_col).
pub fn word_prefix_at(lines: &[String], row: usize, col: usize) -> (&str, usize) {
    if row >= lines.len() {
        return ("", col);
    }
    let line = &lines[row];
    let bytes = line.as_bytes();
    let end = col.min(bytes.len());
    let mut start = end;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    (&line[start..end], start)
}

/// Extract the identifier immediately before a dot.
/// Given `"SELECT schema."`, returns `Some(("schema", 7))`.
/// Returns None if cursor is not in a `identifier.prefix` pattern.
pub fn identifier_before_dot(before_cursor: &str) -> Option<(&str, usize)> {
    let bytes = before_cursor.as_bytes();
    let mut pos = bytes.len();

    // Skip back over current word prefix (after the dot)
    while pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
        pos -= 1;
    }

    // Must have a dot immediately before
    if pos == 0 || bytes[pos - 1] != b'.' {
        return None;
    }
    let dot_pos = pos - 1;

    // Extract identifier before the dot
    let id_end = dot_pos;
    let mut id_start = id_end;
    while id_start > 0
        && (bytes[id_start - 1].is_ascii_alphanumeric() || bytes[id_start - 1] == b'_')
    {
        id_start -= 1;
    }
    if id_start >= id_end {
        return None;
    }

    Some((&before_cursor[id_start..id_end], id_start))
}

/// The dotted names before the cursor: `a.[b c].pre` gives `["a", "b c"]`.
/// Understands `[bracketed]` names and the empty middle part of SQL Server's
/// `database..table`.
pub fn qualifier_chain(before_cursor: &str) -> Vec<String> {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@');
    let mut rest = before_cursor.trim_end_matches(is_word);
    // An opening bracket the cursor is still inside of.
    rest = rest.strip_suffix('[').unwrap_or(rest);
    let mut parts = Vec::new();
    while let Some(before_dot) = rest.strip_suffix('.') {
        if let Some(inner) = before_dot.strip_suffix(']') {
            let Some(open) = inner.rfind('[') else {
                break;
            };
            parts.push(inner[open + 1..].to_string());
            rest = &inner[..open];
        } else {
            let head = before_dot.trim_end_matches(is_word);
            let word = &before_dot[head.len()..];
            if word.is_empty() && !head.ends_with('.') {
                break;
            }
            parts.push(word.to_string());
            rest = head;
        }
    }
    parts.reverse();
    parts
}

/// Detect a `qualifier1.qualifier2.` chain immediately before the cursor.
/// Returns `(qualifier1, qualifier2)` when the text ends with two identifiers
/// separated by a single dot, e.g. `schema1.emp_pkg.<cursor>`.
///
/// Whitespace and word characters after the trailing dot are ignored — i.e.
/// we still match `schema.pkg.get` because the user is in the middle of
/// typing the third identifier.
pub fn two_identifiers_before_dot(before_cursor: &str) -> Option<(&str, &str)> {
    let bytes = before_cursor.as_bytes();
    let mut pos = bytes.len();
    // Skip the in-progress identifier the user is currently typing
    while pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
        pos -= 1;
    }
    if pos == 0 || bytes[pos - 1] != b'.' {
        return None;
    }
    let dot2 = pos - 1;
    // Second identifier (immediately before dot2)
    let id2_end = dot2;
    let mut id2_start = id2_end;
    while id2_start > 0
        && (bytes[id2_start - 1].is_ascii_alphanumeric() || bytes[id2_start - 1] == b'_')
    {
        id2_start -= 1;
    }
    if id2_start >= id2_end {
        return None;
    }
    // Now expect another dot before id2_start
    if id2_start == 0 || bytes[id2_start - 1] != b'.' {
        return None;
    }
    let dot1 = id2_start - 1;
    // First identifier (immediately before dot1)
    let id1_end = dot1;
    let mut id1_start = id1_end;
    while id1_start > 0
        && (bytes[id1_start - 1].is_ascii_alphanumeric() || bytes[id1_start - 1] == b'_')
    {
        id1_start -= 1;
    }
    if id1_start >= id1_end {
        return None;
    }
    Some((
        &before_cursor[id1_start..id1_end],
        &before_cursor[id2_start..id2_end],
    ))
}

/// SQL keywords that precede table/view names.
const TABLE_CONTEXT_KEYWORDS: &[&str] = &[
    "FROM", "JOIN", "INTO", "UPDATE", "TABLE", "VIEW", "INNER", "LEFT", "RIGHT", "FULL", "CROSS",
    "NATURAL",
];

/// A raw table reference extracted from tokens.
pub struct RawTableRef {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
    pub row: usize,
    pub col_start: usize,
    pub col_end: usize,
    /// When this ref is `TABLE(schema.pkg.func(...))` or `TABLE(func(...))`,
    /// we capture the inner function call so completion can resolve its
    /// return type later. None for normal table/view refs.
    pub function_call: Option<TableFunctionCall>,
}

/// A function call that appears inside `TABLE(...)` in a FROM clause.
/// Used to look up the return type so completion can suggest its columns.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TableFunctionCall {
    pub schema: Option<String>,
    pub package: Option<String>,
    pub function: String,
}

/// Try to read `schema.package.function`, `package.function`, or `function`
/// at the current token position, advancing `idx` past whatever was matched.
/// Returns None if no identifier chain was found.
fn parse_inner_function_call(tokens: &[Token<'_>], idx: &mut usize) -> Option<TableFunctionCall> {
    // Skip leading whitespace
    while *idx < tokens.len() && tokens[*idx].kind == TokenKind::Whitespace {
        *idx += 1;
    }
    if *idx >= tokens.len() || tokens[*idx].kind != TokenKind::Word {
        return None;
    }
    let mut parts: Vec<String> = vec![tokens[*idx].text.to_string()];
    *idx += 1;
    while *idx + 1 < tokens.len()
        && tokens[*idx].kind == TokenKind::Dot
        && tokens[*idx + 1].kind == TokenKind::Word
    {
        parts.push(tokens[*idx + 1].text.to_string());
        *idx += 2;
    }
    let (schema, package, function) = match parts.len() {
        1 => (None, None, parts.remove(0)),
        2 => (None, Some(parts.remove(0)), parts.remove(0)),
        3 => (
            Some(parts.remove(0)),
            Some(parts.remove(0)),
            parts.remove(0),
        ),
        _ => {
            // Too long — fall back to using the last as the function name
            let function = parts.pop().unwrap_or_default();
            let package = parts.pop();
            let schema = parts.pop();
            (schema, package, function)
        }
    };
    Some(TableFunctionCall {
        schema,
        package,
        function,
    })
}

/// Skip whitespace tokens starting at `idx`, returning the next non-whitespace index.
fn skip_ws(tokens: &[Token<'_>], mut idx: usize) -> usize {
    while idx < tokens.len() && tokens[idx].kind == TokenKind::Whitespace {
        idx += 1;
    }
    idx
}

/// Skip from an open paren to the matching close paren.
/// `start` must point at the `(` token. Returns the index after the closing `)`.
fn skip_paren_group(tokens: &[Token<'_>], start: usize) -> usize {
    let mut depth: i32 = 1;
    let mut idx = start + 1;
    while idx < tokens.len() && depth > 0 {
        if tokens[idx].kind == TokenKind::Other {
            if tokens[idx].text == "(" {
                depth += 1;
            } else if tokens[idx].text == ")" {
                depth -= 1;
            }
        }
        idx += 1;
    }
    idx
}

/// Join the qualifiers of a table name. The schema SQL Server leaves out in
/// `database..table` is the default one.
pub fn join_qualifiers(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|p| if p.is_empty() { "dbo" } else { *p })
        .collect::<Vec<_>>()
        .join(".")
}

/// Result of parsing a single table reference starting at a Word token.
struct ParsedTableRef {
    schema: Option<String>,
    name: String,
    row: usize,
    col_start: usize,
    col_end: usize,
    function_call: Option<TableFunctionCall>,
    /// Index in the token stream after this table reference (before alias).
    next_idx: usize,
    /// Whether this was an Oracle `TABLE(...)` expression.
    is_table_fn: bool,
}

/// Parse a single table reference at `start`, which must point to a Word token.
/// Handles `schema.table`, plain `table`, and Oracle `TABLE(...)` expressions.
/// Returns `None` if the word is a SQL keyword (not a valid table name).
fn parse_single_table_ref(tokens: &[Token<'_>], start: usize) -> Option<ParsedTableRef> {
    let first = &tokens[start];
    let mut k = start + 1;
    let upper_first = first.text.to_uppercase();

    // Detect Oracle TABLE(...) pseudo-table
    let is_table_fn = upper_first == "TABLE" && {
        let p = skip_ws(tokens, k);
        p < tokens.len() && tokens[p].kind == TokenKind::Other && tokens[p].text == "("
    };

    if is_table_fn {
        // Skip "TABLE" + whitespace to "("
        k = skip_ws(tokens, k);
        // k now at "(", advance past it
        k += 1;
        // Parse the inner function call (schema.pkg.func, pkg.func, or func)
        let fn_call = parse_inner_function_call(tokens, &mut k);
        // Walk to matching close paren of TABLE(...)
        // We're already inside the parens so manually track depth starting at 1
        let mut depth: i32 = 1;
        while k < tokens.len() && depth > 0 {
            if tokens[k].kind == TokenKind::Other {
                if tokens[k].text == "(" {
                    depth += 1;
                } else if tokens[k].text == ")" {
                    depth -= 1;
                }
            }
            k += 1;
        }
        return Some(ParsedTableRef {
            schema: None,
            name: "TABLE".to_string(),
            row: first.row,
            col_start: first.col,
            col_end: first.col + first.text.len(),
            function_call: fn_call,
            next_idx: k,
            is_table_fn: true,
        });
    }

    // schema.table, database.schema.table, database..table
    let mut parts = vec![first.text];
    let mut last = first;
    while k < tokens.len() && tokens[k].kind == TokenKind::Dot {
        if k + 1 < tokens.len() && tokens[k + 1].kind == TokenKind::Word {
            last = &tokens[k + 1];
            parts.push(last.text);
            k += 2;
        } else if k + 2 < tokens.len()
            && tokens[k + 1].kind == TokenKind::Dot
            && tokens[k + 2].kind == TokenKind::Word
        {
            parts.push("");
            k += 1;
        } else {
            break;
        }
    }
    if parts.len() > 1 {
        let name = parts.pop().unwrap_or_default().to_string();
        return Some(ParsedTableRef {
            schema: Some(join_qualifiers(&parts)),
            name,
            row: first.row,
            col_start: first.col,
            col_end: last.col + last.text.len(),
            function_call: None,
            next_idx: k,
            is_table_fn: false,
        });
    }

    // Plain table name — but reject SQL keywords
    if is_sql_keyword(&upper_first) {
        return None;
    }

    Some(ParsedTableRef {
        schema: None,
        name: first.text.to_string(),
        row: first.row,
        col_start: first.col,
        col_end: first.col + first.text.len(),
        function_call: None,
        next_idx: start + 1,
        is_table_fn: false,
    })
}

/// Capture an optional alias after a table reference.
/// Handles `AS alias`, bare `alias` (non-keyword identifier), or no alias.
/// Returns `(alias, next_index)`.
fn capture_alias(tokens: &[Token<'_>], start: usize) -> (Option<String>, usize) {
    let mut idx = skip_ws(tokens, start);

    if idx >= tokens.len() || tokens[idx].kind != TokenKind::Word {
        return (None, idx);
    }

    let alias_upper = tokens[idx].text.to_uppercase();

    if alias_upper == "AS" {
        idx += 1;
        idx = skip_ws(tokens, idx);
        if idx < tokens.len()
            && tokens[idx].kind == TokenKind::Word
            && !is_sql_keyword(&tokens[idx].text.to_uppercase())
        {
            let a = tokens[idx].text.to_string();
            idx += 1;
            return (Some(a), idx);
        }
        return (None, idx);
    }

    if !is_sql_keyword(&alias_upper) {
        let a = tokens[idx].text.to_string();
        idx += 1;
        return (Some(a), idx);
    }

    (None, idx)
}

/// Extract table references from tokens (used as fallback when sqlparser fails).
pub fn extract_table_refs_from_tokens(tokens: &[Token<'_>]) -> Vec<RawTableRef> {
    let mut refs = Vec::new();

    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];

        if token.kind == TokenKind::Word {
            let upper = token.text.to_uppercase();

            if TABLE_CONTEXT_KEYWORDS.contains(&upper.as_str()) {
                // For join modifiers (INNER, LEFT, ...), skip past optional OUTER and JOIN
                let next_idx = if matches!(
                    upper.as_str(),
                    "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL"
                ) {
                    let mut j = skip_ws(tokens, i + 1);
                    if j < tokens.len()
                        && tokens[j].kind == TokenKind::Word
                        && tokens[j].text.to_uppercase() == "OUTER"
                    {
                        j = skip_ws(tokens, j + 1);
                    }
                    if j < tokens.len()
                        && tokens[j].kind == TokenKind::Word
                        && tokens[j].text.to_uppercase() == "JOIN"
                    {
                        j + 1
                    } else {
                        i + 1
                    }
                } else {
                    i + 1
                };

                let mut j = skip_ws(tokens, next_idx);

                // Comma-separated table list
                while j < tokens.len() {
                    if tokens[j].kind != TokenKind::Word {
                        break;
                    }

                    let parsed = match parse_single_table_ref(tokens, j) {
                        Some(p) => p,
                        None => break, // hit a SQL keyword, stop
                    };

                    let mut k = parsed.next_idx;

                    // If the table reference is followed by a parenthesised
                    // call (e.g. my_func(arg, arg)), skip the matching parens
                    // so the alias scan starts AFTER the closing `)`.
                    // (TABLE(...) already advanced past its parens above.)
                    if !parsed.is_table_fn {
                        let p = skip_ws(tokens, k);
                        if p < tokens.len()
                            && tokens[p].kind == TokenKind::Other
                            && tokens[p].text == "("
                        {
                            k = skip_paren_group(tokens, p);
                        }
                    }

                    let (alias, m) = capture_alias(tokens, k);

                    refs.push(RawTableRef {
                        schema: parsed.schema,
                        name: parsed.name,
                        alias,
                        row: parsed.row,
                        col_start: parsed.col_start,
                        col_end: parsed.col_end,
                        function_call: parsed.function_call,
                    });

                    // Check for comma (more tables)
                    let m = skip_ws(tokens, m);
                    if m < tokens.len() && tokens[m].kind == TokenKind::Comma {
                        j = skip_ws(tokens, m + 1);
                    } else {
                        break;
                    }
                }

                i = j;
                continue;
            }
        }

        i += 1;
    }

    refs
}

/// Extract CTE (Common Table Expression) names from `WITH name AS (...)` clauses.
pub fn extract_cte_names(tokens: &[Token<'_>]) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].kind == TokenKind::Word && tokens[i].text.to_uppercase() == "WITH" {
            i += 1;
            // Parse comma-separated CTE definitions: name AS (...), name AS (...)
            loop {
                // Skip whitespace
                while i < tokens.len() && tokens[i].kind == TokenKind::Whitespace {
                    i += 1;
                }
                // Expect CTE name (a word)
                if i >= tokens.len() || tokens[i].kind != TokenKind::Word {
                    break;
                }
                let name = tokens[i].text.to_string();
                let upper = name.to_uppercase();
                // Stop if we hit SELECT (end of WITH clause)
                if upper == "SELECT" || upper == "INSERT" || upper == "UPDATE" || upper == "DELETE"
                {
                    break;
                }
                i += 1;
                // Skip whitespace
                while i < tokens.len() && tokens[i].kind == TokenKind::Whitespace {
                    i += 1;
                }
                // Expect AS
                if i < tokens.len()
                    && tokens[i].kind == TokenKind::Word
                    && tokens[i].text.to_uppercase() == "AS"
                {
                    names.push(name);
                    i += 1;
                    // Skip whitespace and the parenthesized subquery
                    while i < tokens.len() && tokens[i].kind == TokenKind::Whitespace {
                        i += 1;
                    }
                    // Skip the (...) block
                    if i < tokens.len() && tokens[i].text == "(" {
                        let mut depth = 1;
                        i += 1;
                        while i < tokens.len() && depth > 0 {
                            if tokens[i].text == "(" {
                                depth += 1;
                            } else if tokens[i].text == ")" {
                                depth -= 1;
                            }
                            i += 1;
                        }
                    }
                    // Skip whitespace
                    while i < tokens.len() && tokens[i].kind == TokenKind::Whitespace {
                        i += 1;
                    }
                    // If comma, continue to next CTE
                    if i < tokens.len() && tokens[i].text == "," {
                        i += 1;
                        continue;
                    }
                }
                break;
            }
        } else {
            i += 1;
        }
    }
    names
}

/// Backward keyword scanning to determine cursor context.
/// Migrated from ui/completion.rs find_keyword_context.
pub fn find_keyword_context(
    lines: &[String],
    row: usize,
    col: usize,
) -> crate::sql_engine::context::CursorContext {
    use crate::sql_engine::context::CursorContext;

    let mut words = Vec::new();

    // Current line up to cursor
    if row < lines.len() {
        let before = &lines[row][..col.min(lines[row].len())];
        extract_words_reverse(before, &mut words);

        // If cursor is after a space (or at start of line), there is no partial
        // prefix word. Insert an empty sentinel so words[0] (which gets skipped
        // as the "prefix") is always present and the first real token is at i=1.
        let at_word_boundary = before.is_empty()
            || before
                .as_bytes()
                .last()
                .is_some_and(|&b| !b.is_ascii_alphanumeric() && b != b'_');
        if at_word_boundary {
            words.insert(0, String::new());
        }
    }

    // Previous lines in the block
    for r in (0..row).rev() {
        if r < lines.len() {
            extract_words_reverse(&lines[r], &mut words);
        }
    }

    let mut idents_before_keyword = 0;
    // Track parenthesis depth: when scanning backwards, `)` increases depth
    // (entering a paren group), `(` decreases it (leaving).
    // At depth > 0 we're inside parentheses — skip keywords to avoid
    // confusing `ORDER BY` inside `OVER()` with a top-level `ORDER BY`.
    let mut paren_depth: i32 = 0;
    let mut skip_next_over = false;

    for (i, word) in words.iter().enumerate() {
        if i == 0 {
            continue;
        }

        // Track parens
        if word == ")" {
            paren_depth += 1;
            continue;
        }
        if word == "(" {
            if paren_depth > 0 {
                paren_depth -= 1;
                if paren_depth == 0 {
                    skip_next_over = true;
                }
            }
            continue;
        }

        let upper = word.to_uppercase();

        // After exiting a paren group, skip `OVER` so we don't re-enter
        // window function context from the outside.
        if skip_next_over {
            skip_next_over = false;
            if upper == "OVER" {
                continue;
            }
        }

        // Inside parentheses: skip everything (keywords and idents)
        if paren_depth > 0 {
            continue;
        }

        if !is_sql_keyword(&upper) {
            idents_before_keyword += 1;
            continue;
        }

        if let Some(ctx) = classify_keyword(&upper, &words, i, idents_before_keyword) {
            return ctx;
        }
    }

    CursorContext::General
}

/// Pure keyword-to-context mapping. Given a SQL keyword (already uppercase),
/// the reverse word list, the keyword's position in that list, and the count
/// of identifiers seen before this keyword, return the cursor context.
/// Returns `None` when the keyword does not determine context on its own
/// (e.g. `BY` without a preceding `ORDER`/`GROUP`).
fn classify_keyword(
    upper: &str,
    words: &[String],
    idx: usize,
    idents_before: usize,
) -> Option<crate::sql_engine::context::CursorContext> {
    use crate::sql_engine::context::CursorContext;

    match upper {
        "SELECT" => Some(CursorContext::SelectList),
        "FROM" | "JOIN" => {
            // Check if FROM is preceded by DELETE → DML target context
            let is_delete_from = upper == "FROM"
                && words
                    .get(idx + 1)
                    .is_some_and(|w| w.to_uppercase() == "DELETE");
            if is_delete_from {
                if idents_before == 0 {
                    return Some(CursorContext::TableTarget);
                }
                return Some(CursorContext::AfterDeleteTable);
            }
            if idents_before == 0 {
                Some(CursorContext::TableRef)
            } else {
                Some(CursorContext::AfterTableRef)
            }
        }
        "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" => {
            if idents_before == 0 {
                Some(CursorContext::TableRef)
            } else {
                Some(CursorContext::AfterTableRef)
            }
        }
        "WHERE" | "AND" | "OR" | "ON" | "HAVING" => Some(CursorContext::Predicate),
        "INTO" => {
            if words
                .get(idx + 1)
                .is_some_and(|w| w.to_uppercase() == "INSERT")
            {
                if idents_before == 0 {
                    return Some(CursorContext::TableTarget);
                }
                return Some(CursorContext::General);
            }
            if idents_before == 0 {
                Some(CursorContext::TableRef)
            } else {
                Some(CursorContext::SelectList)
            }
        }
        "UPDATE" => {
            if idents_before == 0 {
                Some(CursorContext::TableTarget)
            } else {
                // After UPDATE table_name — suggest SET
                Some(CursorContext::AfterUpdateTable)
            }
        }
        "DELETE" => {
            if idents_before == 0 {
                // DELETE with no idents after → suggest FROM keyword
                Some(CursorContext::General)
            } else {
                // DELETE FROM table — suggest WHERE
                Some(CursorContext::AfterDeleteTable)
            }
        }
        "SET" => {
            if let Some(qn) = find_dml_target_table(words, idx, "UPDATE") {
                Some(CursorContext::SetClause { target_table: qn })
            } else {
                Some(CursorContext::Predicate)
            }
        }
        "BY" => {
            if words.get(idx + 1).is_some_and(|w| {
                let u = w.to_uppercase();
                u == "ORDER" || u == "GROUP"
            }) {
                Some(CursorContext::OrderGroupBy)
            } else {
                None
            }
        }
        "ORDER" | "GROUP" | "OVER" | "PARTITION" => Some(CursorContext::OrderGroupBy),
        "EXEC" | "EXECUTE" | "CALL" => {
            if idents_before == 0 {
                Some(CursorContext::ExecCall)
            } else {
                Some(CursorContext::General)
            }
        }
        "CREATE" | "ALTER" | "DROP" => Some(CursorContext::DdlObject),
        // PL/SQL block keywords: these mark a context boundary.
        // Return General so the scanner stops here instead of
        // looking further back and hitting a stale SELECT/FROM.
        "IF" | "ELSIF" | "THEN" | "ELSE" | "LOOP" | "WHILE" | "FOR" | "BEGIN" | "DECLARE"
        | "EXCEPTION" | "RETURN" | "END" | "CURSOR" | "OPEN" | "CLOSE" | "FETCH" | "EXIT"
        | "CONTINUE" | "RAISE" | "PIPE" | "PRAGMA" | "FUNCTION" | "PROCEDURE" | "PACKAGE"
        | "BODY" | "TYPE" | "RECORD" | "CONSTANT" | "SUBTYPE" | "REPLACE" | "TRIGGER" => {
            Some(CursorContext::General)
        }
        _ => None,
    }
}

/// Extract words and parentheses from a line in reverse order.
/// Parentheses are emitted as `"("` / `")"` tokens so the scanner can track depth.
fn extract_words_reverse(line: &str, words: &mut Vec<String>) {
    let bytes = line.as_bytes();
    let mut pos = bytes.len();

    while pos > 0 {
        // Skip non-word, non-paren characters
        while pos > 0
            && !bytes[pos - 1].is_ascii_alphanumeric()
            && bytes[pos - 1] != b'_'
            && bytes[pos - 1] != b'('
            && bytes[pos - 1] != b')'
        {
            pos -= 1;
        }
        if pos == 0 {
            break;
        }
        // Emit parentheses as single-char tokens
        if bytes[pos - 1] == b'(' || bytes[pos - 1] == b')' {
            words.push(String::from(bytes[pos - 1] as char));
            pos -= 1;
            continue;
        }
        let end = pos;
        while pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
            pos -= 1;
        }
        words.push(line[pos..end].to_string());
    }
}

/// In a reverse word list, scan backward from `start_idx` to find the target
/// table of a DML statement (UPDATE or DELETE). Returns a QualifiedName with
/// optional schema if the table was schema-qualified (e.g. `schema.table`).
///
/// `anchor_kw` is the keyword to stop at (e.g. "UPDATE" or "DELETE").
fn find_dml_target_table(
    words: &[String],
    start_idx: usize,
    anchor_kw: &str,
) -> Option<crate::sql_engine::models::QualifiedName> {
    use crate::sql_engine::models::QualifiedName;

    // Collect identifiers between start_idx and the anchor keyword
    let mut idents = Vec::new();
    for word in words.iter().skip(start_idx + 1) {
        let upper = word.to_uppercase();
        if upper == anchor_kw {
            break;
        }
        // Skip FROM (for DELETE FROM table)
        if upper == "FROM" {
            continue;
        }
        if is_sql_keyword(&upper) {
            break;
        }
        idents.push(word.clone());
    }

    // idents are in reverse order (closest to SET first)
    // For "UPDATE schema.table SET" → idents = ["table", "schema"]
    // For "UPDATE table SET" → idents = ["table"]
    match idents.len() {
        0 => None,
        1 => Some(QualifiedName {
            schema: None,
            name: idents[0].clone(),
        }),
        _ => Some(QualifiedName {
            schema: Some(idents.last()?.clone()),
            name: idents[0].clone(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Keyword detection
// ---------------------------------------------------------------------------

/// Check if a word (already UPPERCASE) is a common SQL/PL/SQL keyword.
/// Used by the context detector to distinguish identifiers from keywords
/// when scanning backwards. Adding a word here means it will NOT be treated
/// as a table name or alias during context detection.
pub fn is_sql_keyword(upper: &str) -> bool {
    matches!(
        upper,
        // DML
        "SELECT"
            | "FROM"
            | "WHERE"
            | "INSERT"
            | "INTO"
            | "VALUES"
            | "UPDATE"
            | "SET"
            | "DELETE"
            | "MERGE"
            | "USING"
            | "TRUNCATE"
            // Joins
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "ON"
            // Logical / predicates
            | "AND"
            | "OR"
            | "NOT"
            | "IN"
            | "EXISTS"
            | "BETWEEN"
            | "LIKE"
            | "IS"
            | "NULL"
            | "ANY"
            // Clauses
            | "ORDER"
            | "BY"
            | "GROUP"
            | "OVER"
            | "PARTITION"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "ASC"
            | "DESC"
            | "DISTINCT"
            | "ALL"
            | "AS"
            | "FETCH"
            | "NEXT"
            | "ROWS"
            | "ONLY"
            // CASE
            | "CASE"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            // Set operations
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "MINUS"
            // CTE
            | "WITH"
            | "RECURSIVE"
            // DDL
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TABLE"
            | "VIEW"
            | "INDEX"
            | "SEQUENCE"
            | "CONSTRAINT"
            | "PRIMARY"
            | "KEY"
            | "FOREIGN"
            | "REFERENCES"
            | "UNIQUE"
            | "DEFAULT"
            | "CASCADE"
            | "RENAME"
            | "TO"
            // Transaction
            | "BEGIN"
            | "COMMIT"
            | "ROLLBACK"
            | "SAVEPOINT"
            // PL/SQL — structure
            | "DECLARE"
            | "BODY"
            | "REPLACE"
            | "PACKAGE"
            | "PROCEDURE"
            | "FUNCTION"
            | "TRIGGER"
            | "TYPE"
            | "SUBTYPE"
            | "RECORD"
            | "OBJECT"
            // PL/SQL — control flow
            | "IF"
            | "ELSIF"
            | "LOOP"
            | "FOR"
            | "WHILE"
            | "EXIT"
            | "CONTINUE"
            | "RETURN"
            | "EXCEPTION"
            | "RAISE"
            // PL/SQL — cursors & bulk
            | "CURSOR"
            | "OPEN"
            | "CLOSE"
            | "BULK"
            | "COLLECT"
            | "FORALL"
            | "PIPE"
            | "ROW"
            | "PIPELINED"
            // PL/SQL — execution
            | "EXECUTE"
            | "IMMEDIATE"
            | "PRAGMA"
            | "EXEC"
            | "CALL"
            // PL/SQL — type modifiers
            | "OF"
            | "CONSTANT"
            | "NOCOPY"
            | "DETERMINISTIC"
            // Data types (common ones that shouldn't be treated as identifiers)
            | "NUMBER"
            | "VARCHAR2"
            | "VARCHAR"
            | "CHAR"
            | "CLOB"
            | "BLOB"
            | "DATE"
            | "TIMESTAMP"
            | "BOOLEAN"
            | "INTEGER"
            | "INT"
            | "FLOAT"
            | "BINARY_INTEGER"
            | "PLS_INTEGER"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_engine::context::CursorContext;

    #[test]
    fn tokenizes_non_ascii_outside_string_literals() {
        // Used to slice one byte out of a multi-byte character and panic.
        let lines = ["SELECT nombre AS \"Año\" /* señal */ FROM t"];
        let tokens = tokenize_sql(&lines);
        assert!(tokens.iter().any(|t| t.text == "ñ"));
        let rebuilt: String = tokens
            .iter()
            .filter(|t| t.col < lines[0].len())
            .map(|t| t.text)
            .collect();
        assert_eq!(rebuilt, lines[0]);
    }

    #[test]
    fn qualifier_chains() {
        assert_eq!(qualifier_chain("SELECT * FROM Sales."), ["Sales"]);
        assert_eq!(qualifier_chain("FROM Sales.dbo.Or"), ["Sales", "dbo"]);
        assert_eq!(qualifier_chain("FROM [my db].[dbo].["), ["my db", "dbo"]);
        assert_eq!(qualifier_chain("FROM Sales..Or"), ["Sales", ""]);
        assert!(qualifier_chain("FROM Orders").is_empty());
        assert!(qualifier_chain("1 + .").is_empty());
        assert_eq!(qualifier_chain("FROM año."), ["año"]);
    }

    #[test]
    fn table_refs_keep_their_database() {
        let refs = |sql: &str| -> Vec<(Option<String>, String, Option<String>)> {
            extract_table_refs_from_tokens(&tokenize_sql(&[sql]))
                .into_iter()
                .map(|r| (r.schema, r.name, r.alias))
                .collect()
        };
        assert_eq!(
            refs("FROM Sales.dbo.Orders o JOIN Audit..Log l ON"),
            [
                (Some("Sales.dbo".into()), "Orders".into(), Some("o".into())),
                (Some("Audit.dbo".into()), "Log".into(), Some("l".into())),
            ]
        );
        assert_eq!(
            refs("FROM hr.emp e"),
            [(Some("hr".into()), "emp".into(), Some("e".into()))]
        );
    }

    fn ctx(sql: &str) -> CursorContext {
        let lines: Vec<String> = sql.lines().map(String::from).collect();
        let row = lines.len() - 1;
        let col = lines[row].len();
        find_keyword_context(&lines, row, col)
    }

    // --- UPDATE ---

    #[test]
    fn update_suggests_table() {
        assert!(matches!(ctx("UPDATE "), CursorContext::TableTarget));
    }

    #[test]
    fn update_table_suggests_set() {
        assert!(matches!(
            ctx("UPDATE orders "),
            CursorContext::AfterUpdateTable
        ));
    }

    #[test]
    fn update_schema_table_suggests_set() {
        assert!(matches!(
            ctx("UPDATE mydb.orders "),
            CursorContext::AfterUpdateTable
        ));
    }

    #[test]
    fn update_set_suggests_columns() {
        match ctx("UPDATE orders SET ") {
            CursorContext::SetClause { target_table } => {
                assert_eq!(target_table.name, "orders");
            }
            other => panic!("expected SetClause, got {other:?}"),
        }
    }

    #[test]
    fn update_set_schema_qualified() {
        match ctx("UPDATE mydb.orders SET ") {
            CursorContext::SetClause { target_table } => {
                assert_eq!(target_table.name, "orders");
                assert_eq!(target_table.schema.as_deref(), Some("mydb"));
            }
            other => panic!("expected SetClause, got {other:?}"),
        }
    }

    #[test]
    fn update_set_value_suggests_where() {
        // After SET col = val, typing next word → still in SetClause (columns + WHERE)
        match ctx("UPDATE orders\nSET total_amount = 2000\n") {
            CursorContext::SetClause { .. } => {}
            other => panic!("expected SetClause, got {other:?}"),
        }
    }

    #[test]
    fn update_where_suggests_predicates() {
        assert!(matches!(
            ctx("UPDATE orders SET total = 1 WHERE "),
            CursorContext::Predicate
        ));
    }

    #[test]
    fn over_clause_suggests_order_partition() {
        // Inside OVER( → should suggest ORDER, PARTITION, BY
        assert!(matches!(ctx("SUM(x) OVER( "), CursorContext::OrderGroupBy));
        assert!(matches!(
            ctx("SUM(x) OVER(\n    "),
            CursorContext::OrderGroupBy
        ));
    }

    #[test]
    fn partition_by_suggests_columns() {
        assert!(matches!(
            ctx("SUM(x) OVER(\n    PARTITION BY "),
            CursorContext::OrderGroupBy
        ));
    }

    #[test]
    fn over_order_by_does_not_escape_to_select() {
        // ORDER BY inside OVER() should NOT resolve to outer SELECT context
        let lines = vec![
            "SELECT".to_string(),
            "    RANK() OVER(".to_string(),
            "        ORDER BY ".to_string(),
        ];
        let context = find_keyword_context(&lines, 2, 17);
        assert!(
            matches!(context, CursorContext::OrderGroupBy),
            "got {context:?}"
        );
    }

    #[test]
    fn after_over_close_paren_is_select_list() {
        // After closing ) of OVER(), should be back in SelectList
        // SELECT RANK() OVER(ORDER BY x) |
        let lines = vec!["SELECT RANK() OVER(ORDER BY x) ".to_string()];
        let context = find_keyword_context(&lines, 0, 31);
        assert!(
            matches!(context, CursorContext::SelectList),
            "got {context:?}"
        );
    }

    #[test]
    fn update_set_value_multiline_where_prefix() {
        // User is typing "w" after value assignment → should still be SetClause
        let lines = vec![
            "UPDATE orders".to_string(),
            "SET total_amount = 2000".to_string(),
            "w".to_string(),
        ];
        let context = find_keyword_context(&lines, 2, 1);
        assert!(
            matches!(context, CursorContext::SetClause { .. }),
            "got {context:?}"
        );
    }

    // --- DELETE ---

    #[test]
    fn delete_from_suggests_table() {
        assert!(matches!(ctx("DELETE FROM "), CursorContext::TableTarget));
    }

    #[test]
    fn delete_from_table_suggests_where() {
        assert!(matches!(
            ctx("DELETE FROM orders "),
            CursorContext::AfterDeleteTable
        ));
    }

    #[test]
    fn delete_where_suggests_predicates() {
        assert!(matches!(
            ctx("DELETE FROM orders WHERE "),
            CursorContext::Predicate
        ));
    }

    // --- SELECT (regression) ---

    #[test]
    fn select_from_still_works() {
        assert!(matches!(ctx("SELECT * FROM "), CursorContext::TableRef));
    }

    #[test]
    fn select_where_still_works() {
        assert!(matches!(
            ctx("SELECT * FROM t WHERE "),
            CursorContext::Predicate
        ));
    }

    #[test]
    fn cursor_on_star_in_select() {
        // Cursor after * on second line → should be SelectList
        let lines = vec!["SELECT ".to_string(), "    *".to_string()];
        let context = find_keyword_context(&lines, 1, 5);
        assert!(
            matches!(context, CursorContext::SelectList),
            "got {context:?}"
        );
    }

    #[test]
    fn cursor_after_star_multiline() {
        // SELECT\n    *\nFROM orders — cursor after * before FROM
        let lines = vec![
            "SELECT".to_string(),
            "    *".to_string(),
            "FROM orders".to_string(),
        ];
        let context = find_keyword_context(&lines, 1, 5);
        assert!(
            matches!(context, CursorContext::SelectList),
            "got {context:?}"
        );
    }
}
