//! The database a script leaves its session in (SQL Server, MySQL).

use crate::core::adapter::{leading_keyword, skip_leading_noise};

/// Database named by the last `USE` that opens a batch of `sql`: the script's
/// first statement, or the first one after a `GO`.
pub fn used_database(sql: &str) -> Option<String> {
    let mut batches = vec![String::new()];
    for line in sql.lines() {
        if line.trim().trim_end_matches(';').eq_ignore_ascii_case("GO") {
            batches.push(String::new());
        } else if let Some(batch) = batches.last_mut() {
            batch.push_str(line);
            batch.push('\n');
        }
    }
    batches.iter().rev().find_map(|batch| use_target(batch))
}

fn use_target(batch: &str) -> Option<String> {
    if leading_keyword(batch) != "USE" {
        return None;
    }
    let rest = batch
        .get(skip_leading_noise(batch) + "USE".len()..)?
        .trim_start();
    let quoted = rest
        .strip_prefix('[')
        .map(|inner| (inner, ']'))
        .or_else(|| rest.strip_prefix('`').map(|inner| (inner, '`')));
    if let Some((inner, close)) = quoted {
        // A doubled closing quote is an escaped one.
        let mut name = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c != close {
                name.push(c);
            } else if chars.next_if_eq(&close).is_some() {
                name.push(close);
            } else {
                return Some(name).filter(|n| !n.is_empty());
            }
        }
        return None;
    }
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@'))
        .collect();
    Some(name).filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::used_database;

    #[test]
    fn finds_the_database_a_script_ends_in() {
        for (sql, database) in [
            ("USE Sales", "Sales"),
            ("USE `my-db`;", "my-db"),
            ("-- go there\nuse Sales;\nSELECT 1", "Sales"),
            ("USE [my ]] db]\nGO\nSELECT 1", "my ] db"),
            ("USE a\nGO\nSELECT 1\ngo\nUSE b;\nGO", "b"),
        ] {
            assert_eq!(used_database(sql).as_deref(), Some(database), "{sql}");
        }
    }

    #[test]
    fn other_uses_of_the_word_do_not_count() {
        for sql in ["SELECT 1", "SELECT 'x\nUSE y'", "USER", "", "USE", "USE ["] {
            assert_eq!(used_database(sql), None, "{sql}");
        }
    }
}
