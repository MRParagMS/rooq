//! Splits a SQL script into statements, respecting quotes, dollar quoting and
//! comments.
//!
//! The runner executes `-- rooq:no-transaction` files one statement at a time,
//! and every script statement by statement so an error names the failing
//! statement and its line; the lints inspect statements one by one too.
//!
//! # Examples
//!
//! ```
//! use rooq::migrate::split::split_statements;
//!
//! let script = "CREATE FUNCTION touch() RETURNS trigger AS $$\n\
//!               BEGIN NEW.updated_at := now(); RETURN NEW; END\n\
//!               $$ LANGUAGE plpgsql;\n\
//!               ALTER TABLE books ADD COLUMN note text DEFAULT 'a;b';";
//! let stmts = split_statements(script);
//! assert_eq!(stmts.len(), 2);
//! assert_eq!(stmts[1].line, 4);
//! ```

/// One statement and the 1-based line it starts on.
///
/// # Examples
///
/// ```
/// let stmts = rooq::migrate::split::split_statements("SELECT 1;\n\nSELECT 2;");
/// assert_eq!(stmts[1].line, 3);
/// assert!(stmts[1].sql.starts_with("SELECT 2"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// The statement's text.
    pub sql: String,
    /// The 1-based line of the script where the statement starts.
    pub line: usize,
}

/// Splits `script` at top-level semicolons. Comment-only fragments are dropped.
///
/// Semicolons inside single-quoted strings, quoted identifiers, dollar-quoted
/// bodies (`$$ … $$`, `$fn$ … $fn$`) and comments don't end a statement.
///
/// # Examples
///
/// ```
/// use rooq::migrate::split::split_statements;
///
/// let stmts = split_statements("-- seed genres\nINSERT INTO genres (name) VALUES ('a;b');\n-- done\n");
/// assert_eq!(stmts.len(), 1);
/// assert_eq!(stmts[0].line, 2);
/// ```
pub fn split_statements(script: &str) -> Vec<Statement> {
    let bytes = script.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut line = 1;
    let mut start_line = 1;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'\'' | b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    if bytes[i] == c {
                        if i + 1 < bytes.len() && bytes[i + 1] == c {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 1;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'$' => {
                // $tag$ … $tag$
                let tag_end = bytes[i + 1..]
                    .iter()
                    .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
                    .map(|p| i + 1 + p);
                match tag_end {
                    Some(e)
                        if bytes[e] == b'$'
                            && !bytes[i + 1..e].first().is_some_and(|b| b.is_ascii_digit()) =>
                    {
                        let tag = &script[i..=e];
                        let body_start = e + 1;
                        match script[body_start..].find(tag) {
                            Some(p) => {
                                line += script[i..body_start + p].matches('\n').count();
                                i = body_start + p + tag.len();
                            }
                            None => i = bytes.len(),
                        }
                    }
                    _ => i += 1,
                }
            }
            b';' => {
                push(&mut out, &script[start..=i], start_line);
                i += 1;
                start = i;
                start_line = line;
            }
            _ => i += 1,
        }
        if start == i {
            start_line = line;
        }
    }
    push(&mut out, &script[start..], start_line);
    out
}

fn push(out: &mut Vec<Statement>, raw: &str, line: usize) {
    if strip_comments(raw)
        .trim()
        .trim_end_matches(';')
        .trim()
        .is_empty()
    {
        return;
    }
    // Report the line of the first non-blank, non-comment content.
    let mut l = line;
    for text_line in raw.lines() {
        let t = text_line.trim();
        if t.is_empty() || t.starts_with("--") {
            l += 1;
        } else {
            break;
        }
    }
    out.push(Statement {
        sql: raw.trim().to_string(),
        line: l.max(line),
    });
}

/// Removes `--` and `/* */` comments outside string literals.
///
/// Text inside single-quoted strings is kept as written, so a `--` inside a
/// string literal survives.
///
/// # Examples
///
/// ```
/// use rooq::migrate::split::strip_comments;
///
/// let sql = strip_comments("SELECT '--kept' /* gone */ FROM books -- gone");
/// assert!(sql.contains("'--kept'"));
/// assert!(!sql.contains("gone"));
/// ```
pub fn strip_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                out.push(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_respecting_quotes_and_comments() {
        let sql = "-- header\nCREATE TABLE a (x text DEFAULT ';');\n/* c; */ INSERT INTO a VALUES ('it''s;');\nSELECT $$ ; $$;\nSELECT $f$ a;b $f$";
        let s = split_statements(sql);
        assert_eq!(s.len(), 4, "{s:?}");
        assert_eq!(s[0].sql, "-- header\nCREATE TABLE a (x text DEFAULT ';');");
        assert_eq!(s[0].line, 2);
        assert!(s[1].sql.ends_with("('it''s;');"));
        assert_eq!(s[1].line, 3);
        assert_eq!(s[2].sql, "SELECT $$ ; $$;");
        assert_eq!(s[3].sql, "SELECT $f$ a;b $f$");
    }

    #[test]
    fn drops_comment_only_fragments() {
        let s = split_statements(
            "-- rooq:no-transaction\nCREATE INDEX CONCURRENTLY i ON t (a);\n-- trailing\n",
        );
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn strips_comments() {
        assert_eq!(
            strip_comments("a -- x\nb /* y */ c '--z'").trim(),
            "a \nb   c '--z'"
        );
    }
}
