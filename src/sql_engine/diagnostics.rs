//! DiagnosticProvider — multi-pass SQL validation and lint rules.
//!
//! Three synchronous passes (instant, no I/O):
//! - Pass 1: Syntax validation via sqlparser (per-dialect)
//! - Pass 2: Semantic validation via SemanticAnalyzer (unknown tables/schemas)
//! - Pass 3: Lint rules (SELECT *, missing WHERE, JOIN without ON)
//!
//! Pass 4 (server-side compilation) is async and handled by the UI layer
//! via the adapter's `compile_check` method with debounce.

use sqlparser::parser::Parser;

use crate::core::models::DatabaseType;
use crate::sql_engine::analyzer::SemanticAnalyzer;
use crate::sql_engine::context::ResolutionErrorKind;
use crate::sql_engine::dialect::SqlDialect;
use crate::sql_engine::metadata::MetadataIndex;
use crate::sql_engine::tokenizer;

// ---------------------------------------------------------------------------
// Diagnostic types
// ---------------------------------------------------------------------------

/// Severity level of a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(dead_code)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

/// Source of the diagnostic (which pass produced it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DiagnosticSource {
    /// Pass 1: sqlparser syntax validation.
    Syntax,
    /// Pass 2: semantic reference validation.
    Semantic,
    /// Pass 3: lint rules.
    Lint,
    /// Pass 4: server-side compilation (async, handled externally).
    Server,
}

/// A single diagnostic with position, message, severity, and source.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Diagnostic {
    pub row: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub message: String,
    pub severity: DiagnosticSeverity,
    pub source: DiagnosticSource,
}

/// Aggregated diagnostics for a buffer.
///
/// Supports source-based updates: replacing diagnostics from one source
/// while preserving diagnostics from other sources. This allows async
/// server diagnostics to arrive without clobbering local results.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct DiagnosticSet {
    items: Vec<Diagnostic>,
    generation: u64,
}

#[allow(dead_code)]
impl DiagnosticSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[Diagnostic] {
        &self.items
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Replace diagnostics from a given source, preserving others.
    pub fn update_source(&mut self, source: DiagnosticSource, diags: Vec<Diagnostic>) {
        self.items.retain(|d| d.source != source);
        self.items.extend(diags);
        self.items.sort_by_key(|d| (d.row, d.col_start));
        self.generation += 1;
    }

    /// Clear all diagnostics.
    pub fn clear(&mut self) {
        self.items.clear();
        self.generation += 1;
    }

    /// Count of error-level diagnostics.
    pub fn error_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .count()
    }

    /// Count of warning-level diagnostics.
    pub fn warning_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Warning)
            .count()
    }
}

// ---------------------------------------------------------------------------
// Diagnostic provider
// ---------------------------------------------------------------------------

/// Multi-pass diagnostic engine. All passes are synchronous.
pub struct DiagnosticProvider<'a> {
    dialect: &'a dyn SqlDialect,
    metadata: &'a MetadataIndex,
}

impl<'a> DiagnosticProvider<'a> {
    pub fn new(dialect: &'a dyn SqlDialect, metadata: &'a MetadataIndex) -> Self {
        Self { dialect, metadata }
    }

    /// Run all local passes (syntax + semantic + lint). Returns diagnostics.
    /// Tokenizes once and shares context across passes.
    pub fn check_local(&self, lines: &[String]) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();

        // Pass 1: Syntax
        self.check_syntax(lines, &mut diagnostics);

        // Shared tokenization for passes 2+3
        let line_strs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let tokens = tokenizer::tokenize_sql(&line_strs);

        // Pass 2: Semantic (table/schema references) + "did you mean?" suggestions
        self.check_references(lines, &mut diagnostics);

        // Pass 3: Lint (uses shared tokens)
        self.check_lint_with_tokens(&tokens, &mut diagnostics);

        diagnostics
    }

    // -----------------------------------------------------------------------
    // Pass 1: Syntax validation
    // -----------------------------------------------------------------------

    fn check_syntax(&self, lines: &[String], out: &mut Vec<Diagnostic>) {
        let dialect = self.dialect.parser_dialect();

        // Pre-compute which lines are inside a PL/SQL anonymous block so the
        // blank-line splitter below doesn't cut `DECLARE .. BEGIN .. END;` in
        // half (common when the user leaves a blank line between the JSON
        // payload and the procedure call). Without this, the tail half would
        // start with a bare `SCHEMA.PKG.PROC(...)` call which sqlparser can't
        // parse as a standalone statement.
        let plsql_mask = compute_plsql_mask(lines);

        // Split into query blocks separated by **two or more** consecutive
        // blank lines. A single blank line stays inside the same block, so a
        // SELECT broken visually like:
        //
        //     SELECT *
        //
        //     FROM orders
        //
        // is treated as one statement (matching `query_block_at_cursor`'s
        // runtime extraction — they MUST agree, otherwise the editor
        // flags as a syntax error something the engine happily executes).
        //
        // Blanks that fall inside a PL/SQL anonymous block don't count as
        // separators at all, so a `DECLARE..BEGIN..END;` with internal blank
        // lines stays intact.
        let mut block_start: Option<usize> = None;
        let mut consecutive_blanks: usize = 0;
        let mut i = 0;
        while i <= lines.len() {
            let at_eof = i == lines.len();
            let in_plsql = !at_eof && plsql_mask.get(i).copied().unwrap_or(false);
            let is_blank = !at_eof && lines[i].trim().is_empty() && !in_plsql;

            if is_blank {
                consecutive_blanks += 1;
            }

            // Flush the current block when we hit a real separator: at EOF,
            // or after 2+ consecutive non-PL/SQL blank lines.
            let separator = at_eof || consecutive_blanks >= 2;
            if separator && let Some(start) = block_start {
                // The block ends at the first blank of the run (or at EOF).
                let end_excl = i - consecutive_blanks;
                if end_excl > start {
                    let block: String = lines[start..end_excl]
                        .iter()
                        .map(|l| l.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Skip linting PL/SQL DDL forms that sqlparser doesn't
                    // support (CREATE OR REPLACE TYPE / PACKAGE / TRIGGER /
                    // etc.). Compiling these is what surfaces real errors
                    // via the database.
                    if !block.trim().is_empty()
                        && !is_unsupported_plsql_ddl(&block)
                        && !has_unsupported_oracle_syntax(&block)
                        && !(self.metadata.db_type() == Some(DatabaseType::SqlServer)
                            && has_unsupported_tsql(&block))
                        && let Err(e) = Parser::parse_sql(dialect.as_ref(), &block)
                    {
                        let msg = e.to_string();
                        let (err_line, err_col) = parse_syntax_error_position(&msg);
                        let file_row = start + err_line.saturating_sub(1);
                        let clean_msg = msg.split(" at Line:").next().unwrap_or(&msg).to_string();
                        // sqlparser counts columns in characters; diagnostic
                        // columns are byte offsets into the line, like the
                        // tokenizer's and the editor's.
                        let line = lines.get(file_row).map(String::as_str).unwrap_or("");
                        let file_col = line
                            .char_indices()
                            .nth(err_col.saturating_sub(1))
                            .map_or(line.len(), |(i, _)| i);
                        let col_end = token_end(line, file_col);
                        out.push(Diagnostic {
                            row: file_row,
                            col_start: file_col,
                            col_end,
                            message: clean_msg,
                            severity: DiagnosticSeverity::Error,
                            source: DiagnosticSource::Syntax,
                        });
                    }
                }
                block_start = None;
            }

            // A non-blank line starts (or continues) a block.
            if !at_eof && !is_blank {
                if block_start.is_none() {
                    block_start = Some(i);
                }
                consecutive_blanks = 0;
            }

            i += 1;
        }
    }

    // -----------------------------------------------------------------------
    // Pass 2: Semantic reference validation
    // -----------------------------------------------------------------------

    fn check_references(&self, lines: &[String], out: &mut Vec<Diagnostic>) {
        // Skip semantic checks when metadata is not yet loaded — avoids
        // false "unknown table/schema" errors during connection warmup.
        if self.metadata.all_schemas().is_empty() {
            return;
        }

        let analyzer = SemanticAnalyzer::new(self.dialect, self.metadata);
        let ctx = analyzer.analyze_for_diagnostics(lines);

        for err in &ctx.resolution_errors {
            let severity = match err.kind {
                ResolutionErrorKind::UnknownSchema | ResolutionErrorKind::UnknownTable => {
                    DiagnosticSeverity::Error
                }
                ResolutionErrorKind::UnknownColumn | ResolutionErrorKind::AmbiguousColumn => {
                    DiagnosticSeverity::Warning
                }
            };
            // "Did you mean?" — fuzzy-match unknown names against metadata
            let suggestion = self.suggest_similar(&err.message, &err.kind);
            let message = if let Some(ref s) = suggestion {
                format!("{} — did you mean '{s}'?", err.message)
            } else {
                err.message.clone()
            };
            out.push(Diagnostic {
                row: err.location.row,
                col_start: err.location.col_start,
                col_end: err.location.col_end,
                message,
                severity,
                source: DiagnosticSource::Semantic,
            });
        }
    }

    // -----------------------------------------------------------------------
    // Pass 3: Lint rules
    // -----------------------------------------------------------------------

    /// Lint using pre-tokenized tokens (avoids re-tokenization).
    fn check_lint_with_tokens(&self, tokens: &[tokenizer::Token<'_>], out: &mut Vec<Diagnostic>) {
        self.lint_select_star_tokens(tokens, out);
        self.lint_missing_where_tokens(tokens, out);
        self.lint_join_without_on_tokens(tokens, out);
    }

    fn lint_select_star_tokens(&self, tokens: &[tokenizer::Token<'_>], out: &mut Vec<Diagnostic>) {
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i].kind == tokenizer::TokenKind::Word
                && tokens[i].text.to_uppercase() == "SELECT"
            {
                // Skip whitespace after SELECT
                let mut j = i + 1;
                while j < tokens.len() && tokens[j].kind == tokenizer::TokenKind::Whitespace {
                    j += 1;
                }
                // Skip optional DISTINCT
                if j < tokens.len()
                    && tokens[j].kind == tokenizer::TokenKind::Word
                    && tokens[j].text.to_uppercase() == "DISTINCT"
                {
                    j += 1;
                    while j < tokens.len() && tokens[j].kind == tokenizer::TokenKind::Whitespace {
                        j += 1;
                    }
                }
                // Check for *
                if j < tokens.len()
                    && tokens[j].kind == tokenizer::TokenKind::Other
                    && tokens[j].text == "*"
                {
                    out.push(Diagnostic {
                        row: tokens[j].row,
                        col_start: tokens[j].col,
                        col_end: tokens[j].col + 1,
                        message: "SELECT * — consider listing columns explicitly".to_string(),
                        severity: DiagnosticSeverity::Warning,
                        source: DiagnosticSource::Lint,
                    });
                }
            }
            i += 1;
        }
    }

    /// Warn about an `UPDATE` / `DELETE` that has no `WHERE`.
    ///
    /// Checked per statement: a `WHERE` elsewhere in the buffer says nothing
    /// about this one. Only a statement that *starts* with the keyword counts,
    /// which leaves `FOR UPDATE`, `ON DELETE CASCADE` and `DO UPDATE SET`
    /// alone.
    fn lint_missing_where_tokens(
        &self,
        tokens: &[tokenizer::Token<'_>],
        out: &mut Vec<Diagnostic>,
    ) {
        for statement in split_statements(tokens) {
            let Some(first) = statement.first() else {
                continue;
            };
            let keyword = first.text.to_uppercase();
            if first.kind != tokenizer::TokenKind::Word
                || !matches!(keyword.as_str(), "UPDATE" | "DELETE")
            {
                continue;
            }
            let has_where = statement.iter().any(|t| {
                t.kind == tokenizer::TokenKind::Word && t.text.eq_ignore_ascii_case("WHERE")
            });
            if !has_where {
                out.push(Diagnostic {
                    row: first.row,
                    col_start: first.col,
                    col_end: first.col + first.text.len(),
                    message: format!("{keyword} without WHERE clause"),
                    severity: DiagnosticSeverity::Warning,
                    source: DiagnosticSource::Lint,
                });
            }
        }
    }

    fn lint_join_without_on_tokens(
        &self,
        tokens: &[tokenizer::Token<'_>],
        out: &mut Vec<Diagnostic>,
    ) {
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i].kind == tokenizer::TokenKind::Word
                && tokens[i].text.to_uppercase() == "JOIN"
            {
                let join_token = &tokens[i];
                // Scan forward for ON or another JOIN/WHERE (which would mean ON is missing)
                let mut j = i + 1;
                let mut found_on = false;
                while j < tokens.len() {
                    if tokens[j].kind == tokenizer::TokenKind::Word {
                        let upper = tokens[j].text.to_uppercase();
                        if upper == "ON" || upper == "USING" {
                            found_on = true;
                            break;
                        }
                        // Hit another clause → ON is missing
                        if matches!(
                            upper.as_str(),
                            "JOIN"
                                | "LEFT"
                                | "RIGHT"
                                | "INNER"
                                | "FULL"
                                | "CROSS"
                                | "NATURAL"
                                | "WHERE"
                                | "ORDER"
                                | "GROUP"
                                | "HAVING"
                                | "LIMIT"
                                | "UNION"
                                | "INTERSECT"
                                | "EXCEPT"
                        ) {
                            break;
                        }
                    }
                    j += 1;
                }

                // CROSS JOIN and NATURAL JOIN don't need ON
                let is_cross_or_natural = if i > 0 {
                    let mut k = i - 1;
                    while k > 0 && tokens[k].kind == tokenizer::TokenKind::Whitespace {
                        k -= 1;
                    }
                    tokens[k].kind == tokenizer::TokenKind::Word
                        && matches!(tokens[k].text.to_uppercase().as_str(), "CROSS" | "NATURAL")
                } else {
                    false
                };

                if !found_on && !is_cross_or_natural {
                    out.push(Diagnostic {
                        row: join_token.row,
                        col_start: join_token.col,
                        col_end: join_token.col + join_token.text.len(),
                        message: "JOIN without ON clause".to_string(),
                        severity: DiagnosticSeverity::Warning,
                        source: DiagnosticSource::Lint,
                    });
                }
            }
            i += 1;
        }
    }

    /// Suggest a similar name from metadata when a table/schema/column is unknown.
    fn suggest_similar(&self, error_msg: &str, kind: &ResolutionErrorKind) -> Option<String> {
        use crate::sql_engine::completion::fuzzy_match;
        use crate::sql_engine::metadata::ObjectKind;

        // Extract the unknown name from the error message
        let name = error_msg
            .strip_prefix("Unknown table '")
            .or_else(|| error_msg.strip_prefix("Unknown schema '"))
            .or_else(|| error_msg.strip_prefix("Unknown column '"))
            .and_then(|s| s.strip_suffix('\''))?;

        let candidates: Vec<String> = match kind {
            ResolutionErrorKind::UnknownTable => {
                let kinds = &[ObjectKind::Table, ObjectKind::View];
                self.metadata
                    .objects_by_kind(None, kinds)
                    .iter()
                    .map(|e| e.display_name.clone())
                    .collect()
            }
            ResolutionErrorKind::UnknownSchema => self
                .metadata
                .all_schemas()
                .iter()
                .map(|s| s.to_string())
                .collect(),
            _ => return None,
        };

        // Find the best fuzzy match with a reasonable threshold
        let mut best: Option<(String, i32)> = None;
        for candidate in &candidates {
            if let Some(m) = fuzzy_match(name, candidate)
                && m.score > 200
                && best.as_ref().is_none_or(|(_, s)| m.score > *s)
            {
                best = Some((candidate.clone(), m.score));
            }
        }
        best.map(|(name, _)| name)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Byte offset where the token starting at byte `start` of `line` ends: the
/// whole identifier or number, or a single character for anything else.
/// Always at least one past `start`, so an error reported at end of line
/// still has a cell to mark.
pub fn token_end(line: &str, start: usize) -> usize {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#');
    let mut end = start;
    for (i, c) in line.get(start..).unwrap_or("").char_indices() {
        if i > 0 && !is_word(c) {
            break;
        }
        end = start + i + c.len_utf8();
        if !is_word(c) {
            break;
        }
    }
    end.max(start + 1)
}

/// Split a token stream into statements, dropping whitespace and the content
/// of block comments. A statement ends at `;` or at a run of two or more
/// blank lines — the same separator the syntax pass and the executor use.
fn split_statements<'t, 'a>(
    tokens: &'t [tokenizer::Token<'a>],
) -> Vec<Vec<&'t tokenizer::Token<'a>>> {
    use tokenizer::TokenKind;

    let mut statements = Vec::new();
    let mut current: Vec<&tokenizer::Token<'a>> = Vec::new();
    let mut in_comment = false;
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        let next_is = |text: &str| {
            tokens
                .get(i + 1)
                .is_some_and(|n| n.kind == TokenKind::Other && n.text == text)
        };
        if in_comment {
            if token.text == "*" && next_is("/") {
                in_comment = false;
                i += 1;
            }
        } else if token.kind == TokenKind::Other && token.text == "/" && next_is("*") {
            in_comment = true;
            i += 1;
        } else if token.kind == TokenKind::Other && token.text == ";" {
            statements.push(std::mem::take(&mut current));
        } else if token.kind != TokenKind::Whitespace {
            if current.last().is_some_and(|prev| token.row > prev.row + 2) {
                statements.push(std::mem::take(&mut current));
            }
            current.push(token);
        }
        i += 1;
    }
    statements.push(current);
    statements
}

/// Mark every line that is part of a PL/SQL anonymous block (DECLARE / BEGIN
/// .. END;) so the blank-line block splitter can skip over interior blank
/// lines. Tracks BEGIN/END nesting and ignores the non-terminal END forms
/// (END IF, END LOOP, END CASE, END WHILE, END FOR).
fn compute_plsql_mask(lines: &[String]) -> Vec<bool> {
    let mut mask = vec![false; lines.len()];
    let mut i = 0;
    let n = lines.len();
    while i < n {
        let trimmed_upper = lines[i].trim().to_ascii_uppercase();
        let starts_block = trimmed_upper.starts_with("DECLARE")
            || trimmed_upper == "BEGIN"
            || trimmed_upper.starts_with("BEGIN ")
            || trimmed_upper.starts_with("BEGIN\t")
            || trimmed_upper.starts_with("BEGIN;");
        if !starts_block {
            i += 1;
            continue;
        }
        // Walk forward, counting BEGIN vs terminating END tokens. We only
        // mark lines as PL/SQL once we've actually seen a BEGIN (a DECLARE
        // preamble isn't itself a PL/SQL block until the BEGIN appears).
        let start = i;
        let mut depth: i32 = 0;
        let mut saw_begin = false;
        let mut j = i;
        while j < n {
            // Strip line comments so `-- END;` in a comment doesn't close.
            let code_upper = lines[j].to_ascii_uppercase();
            let code = code_upper.split("--").next().unwrap_or("");
            let bytes = code.as_bytes();
            // Count BEGIN tokens on this line.
            for tok in code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                if tok == "BEGIN" {
                    depth += 1;
                    saw_begin = true;
                }
            }
            // Count terminating END / END <label>; tokens (skipping the
            // control-flow enders).
            for (pos, _) in code.match_indices("END") {
                let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
                let after_ok = pos + 3 == bytes.len()
                    || !(bytes[pos + 3].is_ascii_alphanumeric() || bytes[pos + 3] == b'_');
                if !before_ok || !after_ok {
                    continue;
                }
                let rest = code[pos + 3..].trim_start();
                if rest.starts_with(';') {
                    depth -= 1;
                    continue;
                }
                if let Some(ident_end) = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                {
                    let ident = &rest[..ident_end];
                    let after = rest[ident_end..].trim_start();
                    if after.starts_with(';')
                        && !matches!(ident, "IF" | "LOOP" | "CASE" | "WHILE" | "FOR")
                    {
                        depth -= 1;
                    }
                }
            }
            if saw_begin && depth <= 0 {
                mask[start..=j].fill(true);
                i = j + 1;
                break;
            }
            j += 1;
        }
        if j >= n {
            // Unterminated — still mark the tail so sqlparser doesn't see it
            // as a bunch of stray statements.
            if saw_begin
                || trimmed_upper.starts_with("DECLARE")
                || trimmed_upper.starts_with("BEGIN")
            {
                mask[start..n].fill(true);
            }
            break;
        }
    }
    mask
}

/// True for PL/SQL DDL forms that the underlying sqlparser crate doesn't
/// support (Oracle TYPE / PACKAGE / TRIGGER bodies, anonymous blocks, etc.).
/// We don't surface "syntax errors" for these — the user gets real errors
/// from the database when they compile via <leader>+s+s anyway.
/// Oracle-specific DML syntax that sqlparser cannot parse.
fn has_unsupported_oracle_syntax(block: &str) -> bool {
    let upper = block.to_ascii_uppercase();
    upper.contains("CONNECT BY") || upper.contains("START WITH")
}

/// T-SQL that sqlparser does not parse, for which a syntax error says nothing
/// about the statement: scripts split by `GO`, statements that are not
/// separated by `;`, procedural code, and clauses of SQL Server's own.
fn has_unsupported_tsql(block: &str) -> bool {
    const STARTERS: &[&str] = &[
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "WITH",
        "EXEC",
        "EXECUTE",
        "USE",
        "SET",
        "DECLARE",
        "IF",
        "WHILE",
        "BEGIN",
        "PRINT",
        "GO",
        "CREATE",
        "ALTER",
        "DROP",
        "TRUNCATE",
        "RETURN",
        "THROW",
        "RAISERROR",
    ];
    const OWN: &[&str] = &[
        "USE", "SET", "DECLARE", "IF", "WHILE", "BEGIN", "PRINT", "GO", "EXEC", "EXECUTE", "MERGE",
        "APPLY", "OUTPUT", "PIVOT", "UNPIVOT", "OPTION", "ALTER", "CREATE", "DBCC", "XML", "JSON",
        "OPENJSON", "AT", "PERCENT", "TIES", "WITHIN",
    ];
    let lines: Vec<&str> = block.lines().collect();
    let tokens = tokenizer::tokenize_sql(&lines);
    let words: Vec<String> = tokens
        .iter()
        .filter(|t| t.kind == tokenizer::TokenKind::Word)
        .map(|t| t.text.to_uppercase())
        .collect();
    // `UPDATE t SET` is plain SQL; a block that opens with UPDATE has no
    // other reason to say SET.
    let opens_update = words.first().is_some_and(|w| w == "UPDATE");
    if words
        .iter()
        .any(|w| OWN.contains(&w.as_str()) && !(w == "SET" && opens_update))
    {
        return true;
    }
    // `database..table`.
    if tokens
        .windows(2)
        .any(|w| w.iter().all(|t| t.kind == tokenizer::TokenKind::Dot))
    {
        return true;
    }
    // Several statements, one per line start, with nothing between them.
    let statements = lines
        .iter()
        .filter_map(|l| l.split(|c: char| !c.is_alphanumeric()).next())
        .filter(|w| matches!(w.to_uppercase().as_str(), s if STARTERS.contains(&s)))
        .count();
    statements > 1
}

fn is_unsupported_plsql_ddl(block: &str) -> bool {
    let trimmed = block.trim_start().to_ascii_uppercase();
    // Strip leading line comments / whitespace so the prefix check is robust.
    let mut s = trimmed.as_str();
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            // Skip the rest of the line.
            s = rest.split_once('\n').map(|(_, after)| after).unwrap_or("");
            continue;
        }
        break;
    }
    // CREATE [OR REPLACE] [EDITIONABLE | NONEDITIONABLE] {TYPE | PACKAGE [BODY] | TRIGGER}
    if s.starts_with("CREATE ") {
        let after = s.trim_start_matches("CREATE ").trim_start();
        let after = after
            .strip_prefix("OR REPLACE ")
            .map(|r| r.trim_start())
            .unwrap_or(after);
        let after = after
            .strip_prefix("EDITIONABLE ")
            .or_else(|| after.strip_prefix("NONEDITIONABLE "))
            .map(|r| r.trim_start())
            .unwrap_or(after);
        if after.starts_with("TYPE ")
            || after.starts_with("PACKAGE ")
            || after.starts_with("TRIGGER ")
            || after.starts_with("PROCEDURE ")
            || after.starts_with("FUNCTION ")
        {
            return true;
        }
    }
    // DECLARE / BEGIN-only blocks (anonymous PL/SQL) — sqlparser refuses these.
    s.starts_with("DECLARE") || s.starts_with("BEGIN")
}

/// Parse line/column from sqlparser error messages.
/// Format: "Expected ..., found: ... at Line: 5, Column 10" — sqlparser has
/// written the column both with and without a colon across versions, so the
/// number is taken from whatever follows the label.
fn parse_syntax_error_position(msg: &str) -> (usize, usize) {
    let number_after = |label: &str| {
        let rest = &msg[msg.rfind(label)? + label.len()..];
        let digits: String = rest
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<usize>().ok()
    };
    (
        number_after("Line").unwrap_or(1),
        number_after("Column").unwrap_or(1),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_engine::dialect::OracleDialect;
    use crate::sql_engine::metadata::{MetadataIndex, ObjectKind};
    use crate::sql_engine::models::ResolvedColumn;

    #[test]
    fn plsql_mask_spans_blank_lines_inside_begin_end() {
        // Repro: anonymous PL/SQL block with a blank line between the JSON
        // payload and the procedure call. The whole DECLARE..END; must be
        // marked as PL/SQL so the syntax splitter doesn't feed the second
        // half ("PLANTAFISICA.PKG...") to sqlparser as a stray statement.
        let src = r#"DECLARE
  v_json JSON;
BEGIN
  v_json := JSON('{"x": 1}');

  PLANTAFISICA.PKG_EDEPORTIVOS.SP_CREAREVENTO(
    P_JSON => v_json
  );
END;"#;
        let lines: Vec<String> = src.lines().map(|s| s.to_string()).collect();
        let mask = compute_plsql_mask(&lines);
        assert!(
            mask.iter().all(|&b| b),
            "every line should be marked PL/SQL: {mask:?}"
        );

        // And no syntax diagnostic should fire for the whole block.
        let idx = MetadataIndex::new();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);
        let mut diags = Vec::new();
        provider.check_syntax(&lines, &mut diags);
        assert!(
            diags.is_empty(),
            "expected no syntax diagnostics for PL/SQL block, got: {diags:?}"
        );
    }

    #[test]
    fn plsql_mask_leaves_surrounding_sql_alone() {
        // A SELECT followed by a DECLARE block followed by another SELECT —
        // only the middle range should be marked.
        let src = "SELECT 1 FROM dual;\n\nDECLARE\n  x NUMBER;\nBEGIN\n  NULL;\nEND;\n\nSELECT 2 FROM dual;";
        let lines: Vec<String> = src.lines().map(|s| s.to_string()).collect();
        let mask = compute_plsql_mask(&lines);
        assert!(!mask[0], "line 0 (first SELECT) should NOT be PL/SQL");
        assert!(mask[2], "DECLARE line should be PL/SQL");
        assert!(mask[6], "END; line should be PL/SQL");
        assert!(!mask[8], "trailing SELECT should NOT be PL/SQL");
    }

    #[test]
    fn skips_oracle_create_or_replace_type() {
        assert!(is_unsupported_plsql_ddl(
            "CREATE OR REPLACE TYPE emp_obj AS OBJECT (id NUMBER)"
        ));
        assert!(is_unsupported_plsql_ddl(
            "  CREATE OR REPLACE EDITIONABLE PACKAGE emp_pkg AS\n  END;"
        ));
        assert!(is_unsupported_plsql_ddl(
            "CREATE TRIGGER my_trg BEFORE INSERT"
        ));
        assert!(is_unsupported_plsql_ddl(
            "DECLARE x NUMBER; BEGIN NULL; END;"
        ));
        assert!(is_unsupported_plsql_ddl("BEGIN NULL; END;"));
        // Should NOT skip — these the parser should still validate.
        assert!(!is_unsupported_plsql_ddl("CREATE TABLE t (id NUMBER)"));
        assert!(!is_unsupported_plsql_ddl("SELECT * FROM dual"));
        assert!(!is_unsupported_plsql_ddl(
            "CREATE OR REPLACE VIEW v AS SELECT 1 FROM dual"
        ));
    }

    fn sql_server_errors(sql: &str) -> Vec<String> {
        let mut idx = MetadataIndex::new();
        idx.set_db_type(DatabaseType::SqlServer);
        idx.set_catalogs(["Sales", "Audit", "Cold"]);
        for schema in ["Sales.dbo", "Sales.crm", "Audit.dbo"] {
            idx.add_schema(schema);
        }
        idx.add_object("Sales.dbo", "Orders", ObjectKind::Table);
        idx.add_object("Sales.crm", "Clients", ObjectKind::Table);
        idx.add_object("Audit.dbo", "Log", ObjectKind::Table);
        idx.set_current_schema("Sales.dbo");
        let lines: Vec<String> = sql.lines().map(str::to_string).collect();
        let dialect = crate::sql_engine::dialect::SqlServerDialect;
        DiagnosticProvider::new(&dialect, &idx)
            .check_local(&lines)
            .into_iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn t_sql_that_runs_is_not_flagged() {
        for sql in [
            "SELECT o.id FROM Orders o",
            "SELECT o.id FROM dbo.Orders o JOIN crm.Clients c ON c.id = o.id",
            "SELECT l.id FROM Audit.dbo.Log l",
            "SELECT l.id FROM [Audit].[dbo].[Log] l",
            "SELECT l.id FROM Audit..Log l",
            "SELECT x.id FROM Cold.any.Thing x",
            "SELECT x.id FROM LinkedSrv.Db.dbo.Thing x",
            "SELECT t.name FROM sys.tables t",
            "SELECT t.name FROM Audit.sys.tables t",
            "SELECT t.id FROM #temp t",
            "SELECT t.id FROM @rows t",
            "USE Audit\nGO\nSELECT * FROM sys.tables\nGO",
            "DECLARE @x int = 1\nSELECT * FROM Orders WHERE id = @x",
            "INSERT INTO Orders (id) OUTPUT inserted.id VALUES (1)",
            "SELECT o.id, a.n FROM Orders o CROSS APPLY (SELECT 1 AS n) a",
            "SELECT TOP 10 * FROM Orders WITH (NOLOCK)",
        ] {
            assert_eq!(sql_server_errors(sql), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn t_sql_names_are_checked_in_their_database() {
        for (sql, expected) in [
            ("SELECT id FROM Log", "Unknown table/view 'Log'"),
            ("SELECT id FROM Nope.dbo.Log", "Unknown database 'Nope'"),
            ("SELECT id FROM Audit.dbo.Orders", "Unknown table/view"),
            ("SELECT id FROM nope.Orders", "Unknown schema 'nope'"),
            ("SELEC id FROM Orders", "sql parser error"),
        ] {
            let errors = sql_server_errors(sql);
            assert!(
                errors.iter().any(|e| e.starts_with(expected)),
                "{sql}: {errors:?}"
            );
        }
    }

    fn test_index() -> MetadataIndex {
        let mut idx = MetadataIndex::new();
        idx.set_db_type(crate::core::models::DatabaseType::Oracle);
        idx.set_current_schema("HR");
        idx.add_schema("HR");
        idx.add_object("HR", "EMPLOYEES", ObjectKind::Table);
        idx.add_object("HR", "DEPARTMENTS", ObjectKind::Table);

        idx.cache_columns(
            "HR",
            "EMPLOYEES",
            vec![ResolvedColumn {
                name: "EMPLOYEE_ID".into(),
                data_type: "NUMBER".into(),
                nullable: false,
                is_primary_key: true,
                table_schema: "HR".into(),
                table_name: "EMPLOYEES".into(),
            }],
        );
        idx
    }

    // -- DiagnosticSet tests --

    #[test]
    fn diagnostic_set_update_source_preserves_others() {
        let mut set = DiagnosticSet::new();
        set.update_source(
            DiagnosticSource::Syntax,
            vec![Diagnostic {
                row: 0,
                col_start: 0,
                col_end: 5,
                message: "syntax err".into(),
                severity: DiagnosticSeverity::Error,
                source: DiagnosticSource::Syntax,
            }],
        );
        set.update_source(
            DiagnosticSource::Lint,
            vec![Diagnostic {
                row: 1,
                col_start: 0,
                col_end: 8,
                message: "SELECT *".into(),
                severity: DiagnosticSeverity::Warning,
                source: DiagnosticSource::Lint,
            }],
        );
        assert_eq!(set.items().len(), 2);
        assert_eq!(set.error_count(), 1);
        assert_eq!(set.warning_count(), 1);

        // Replace syntax: keeps lint
        set.update_source(DiagnosticSource::Syntax, vec![]);
        assert_eq!(set.items().len(), 1);
        assert_eq!(set.items()[0].source, DiagnosticSource::Lint);
    }

    #[test]
    fn diagnostic_set_clear() {
        let mut set = DiagnosticSet::new();
        let gen_before = set.generation();
        set.update_source(
            DiagnosticSource::Syntax,
            vec![Diagnostic {
                row: 0,
                col_start: 0,
                col_end: 1,
                message: "err".into(),
                severity: DiagnosticSeverity::Error,
                source: DiagnosticSource::Syntax,
            }],
        );
        set.clear();
        assert!(set.is_empty());
        assert!(set.generation() > gen_before);
    }

    #[test]
    fn diagnostic_set_sorted_by_position() {
        let mut set = DiagnosticSet::new();
        set.update_source(
            DiagnosticSource::Lint,
            vec![
                Diagnostic {
                    row: 2,
                    col_start: 0,
                    col_end: 1,
                    message: "b".into(),
                    severity: DiagnosticSeverity::Warning,
                    source: DiagnosticSource::Lint,
                },
                Diagnostic {
                    row: 0,
                    col_start: 5,
                    col_end: 6,
                    message: "a".into(),
                    severity: DiagnosticSeverity::Warning,
                    source: DiagnosticSource::Lint,
                },
            ],
        );
        assert_eq!(set.items()[0].row, 0);
        assert_eq!(set.items()[1].row, 2);
    }

    // -- Syntax pass tests --

    #[test]
    fn syntax_error_detected() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELEC * FROM employees".into()];
        let diags = provider.check_local(&lines);

        let syntax_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Syntax)
            .collect();
        assert!(!syntax_errs.is_empty());
        assert_eq!(syntax_errs[0].severity, DiagnosticSeverity::Error);
    }

    #[test]
    fn valid_sql_no_syntax_error() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM employees".into()];
        let diags = provider.check_local(&lines);

        let syntax_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Syntax)
            .collect();
        assert!(syntax_errs.is_empty());
    }

    // -- Semantic pass tests --

    #[test]
    fn unknown_table_semantic_error() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM nonexistent_table".into()];
        let diags = provider.check_local(&lines);

        let sem_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Semantic)
            .collect();
        assert!(!sem_errs.is_empty());
        assert!(sem_errs[0].message.contains("Unknown table"));
    }

    #[test]
    fn known_table_no_semantic_error() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM employees".into()];
        let diags = provider.check_local(&lines);

        let sem_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Semantic)
            .collect();
        assert!(sem_errs.is_empty());
    }

    // -- Lint pass tests --

    #[test]
    fn lint_select_star_warning() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM employees".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("SELECT *"))
            .collect();
        assert_eq!(lint_warns.len(), 1);
        assert_eq!(lint_warns[0].severity, DiagnosticSeverity::Warning);
    }

    #[test]
    fn lint_no_warning_for_named_columns() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT employee_id FROM employees".into()];
        let diags = provider.check_local(&lines);

        let lint_star: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("SELECT *"))
            .collect();
        assert!(lint_star.is_empty());
    }

    #[test]
    fn lint_delete_without_where() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["DELETE FROM employees".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("without WHERE"))
            .collect();
        assert!(!lint_warns.is_empty());
    }

    #[test]
    fn lint_update_without_where() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["UPDATE employees SET name = 'x'".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("without WHERE"))
            .collect();
        assert!(!lint_warns.is_empty());
    }

    #[test]
    fn lint_no_warning_with_where() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["DELETE FROM employees WHERE id = 1".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("without WHERE"))
            .collect();
        assert!(lint_warns.is_empty());
    }

    #[test]
    fn lint_join_without_on() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM employees JOIN departments WHERE 1=1".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("JOIN without ON"))
            .collect();
        assert!(!lint_warns.is_empty());
    }

    #[test]
    fn lint_join_with_on_no_warning() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> =
            vec!["SELECT * FROM employees e JOIN departments d ON e.dept_id = d.id".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("JOIN without ON"))
            .collect();
        assert!(lint_warns.is_empty());
    }

    #[test]
    fn lint_cross_join_no_warning() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT * FROM employees CROSS JOIN departments".into()];
        let diags = provider.check_local(&lines);

        let lint_warns: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("JOIN without ON"))
            .collect();
        assert!(lint_warns.is_empty());
    }

    // -- Multi-pass integration --

    #[test]
    fn all_three_passes_produce_results() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        // This SQL has: syntax error (SELEC), and if it parsed,
        // would have SELECT * lint warning. But syntax error stops parsing.
        // Let's use valid SQL that triggers multiple passes:
        let lines: Vec<String> = vec!["DELETE * FROM nonexistent".into()];
        let diags = provider.check_local(&lines);

        // Should have: syntax error (DELETE *), semantic error (nonexistent),
        // and/or lint warnings depending on what parses
        assert!(!diags.is_empty());
    }

    #[test]
    fn multiple_query_blocks_validated_independently() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        // Two blocks separated by two blank lines (the real splitter
        // threshold — a single blank line keeps them in the same block).
        let lines: Vec<String> = vec![
            "SELECT * FROM employees".into(),
            "".into(),
            "".into(),
            "SELEC * FROM departments".into(),
        ];
        let diags = provider.check_local(&lines);

        // First block: valid syntax, but has SELECT * lint warning
        // Second block: syntax error
        let syntax_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Syntax)
            .collect();
        assert!(!syntax_errs.is_empty());
        // Syntax error should be on row 3 (the "SELEC" line)
        assert_eq!(syntax_errs[0].row, 3);
    }

    #[test]
    fn single_blank_line_does_not_split_query() {
        // Repro: user's case. A SELECT visually broken with a single
        // blank line between the projection and the FROM clause must be
        // treated as ONE statement — same contract as the runtime
        // `query_block_at_cursor` extractor — and produce ZERO syntax
        // diagnostics.
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);

        let lines: Vec<String> = vec!["SELECT *".into(), "".into(), "FROM employees".into()];
        let diags = provider.check_local(&lines);

        let syntax_errs: Vec<&Diagnostic> = diags
            .iter()
            .filter(|d| d.source == DiagnosticSource::Syntax)
            .collect();
        assert!(
            syntax_errs.is_empty(),
            "single blank line should not split — got: {syntax_errs:?}"
        );
    }

    fn where_warnings(sql: &str) -> Vec<Diagnostic> {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);
        let lines: Vec<String> = sql.lines().map(String::from).collect();
        provider
            .check_local(&lines)
            .into_iter()
            .filter(|d| d.source == DiagnosticSource::Lint && d.message.contains("without WHERE"))
            .collect()
    }

    #[test]
    fn lint_where_is_checked_per_statement() {
        // A WHERE in another statement used to silence the warning for the
        // whole buffer, and only the first offender was ever reported.
        let warns = where_warnings(
            "SELECT * FROM employees WHERE id = 1;\nDELETE FROM employees;\nUPDATE employees SET name = 'x';",
        );
        assert_eq!(warns.len(), 2, "{warns:?}");
        assert_eq!((warns[0].row, warns[1].row), (1, 2));
    }

    #[test]
    fn lint_where_ignores_update_and_delete_as_clauses() {
        assert!(where_warnings("SELECT * FROM employees FOR UPDATE").is_empty());
        assert!(
            where_warnings("ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES u (a) ON DELETE CASCADE")
                .is_empty()
        );
        assert!(where_warnings("/* DELETE everything later */\nSELECT 1 FROM dual").is_empty());
    }

    #[test]
    fn syntax_error_column_is_a_byte_offset_on_non_ascii_lines() {
        let idx = test_index();
        let dialect = OracleDialect;
        let provider = DiagnosticProvider::new(&dialect, &idx);
        let lines: Vec<String> = vec!["SELECT 'ñññññññññ' x y z FROM dual".into()];
        let diags = provider.check_local(&lines);
        let err = diags
            .iter()
            .find(|d| d.source == DiagnosticSource::Syntax)
            .expect("the stray alias is a syntax error");
        // Slicing with the reported columns must not land inside a character.
        assert!(lines[0].is_char_boundary(err.col_start));
        assert!(lines[0].is_char_boundary(err.col_end.min(lines[0].len())));
        assert_eq!(&lines[0][err.col_start..err.col_end], "y", "{err:?}");
    }
}
