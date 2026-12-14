//! PostgreSQL's default object names, mirrored from `rooq_types::ident` so key
//! constants (`Book::PKEY`) can be computed at expansion time.

const MAX_IDENT_LEN: usize = 63;

pub fn make_object_name(name1: &str, name2: &str, label: &str) -> String {
    let overhead = if name2.is_empty() { 0 } else { 1 } + 1 + label.len();
    let mut len1 = name1.len();
    let mut len2 = name2.len();
    while len1 + len2 + overhead > MAX_IDENT_LEN {
        if len1 > len2 {
            len1 -= 1;
        } else {
            len2 -= 1;
        }
    }
    let n1 = truncate(name1, len1);
    let n2 = truncate(name2, len2);
    if n2.is_empty() {
        format!("{n1}_{label}")
    } else {
        format!("{n1}_{n2}_{label}")
    }
}

fn truncate(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `Book::ISBN_KEY` from `books_isbn_key`.
pub fn const_ident(table: &str, constraint: &str) -> String {
    let stem = constraint
        .strip_prefix(&format!("{table}_"))
        .unwrap_or(constraint);
    let mut s: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if s.chars().next().is_none_or(|c| c.is_ascii_digit()) {
        s.insert(0, '_');
    }
    s
}

/// Quotes an identifier for SQL written by the macro (generated checks):
/// plain lower-case names stay bare, anything else is double-quoted.
pub fn quote_ident(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    const RESERVED: &[&str] = &[
        "all", "and", "any", "array", "as", "asc", "check", "collate", "column", "constraint",
        "create", "default", "desc", "distinct", "do", "else", "end", "false", "for", "foreign",
        "from", "grant", "group", "having", "in", "into", "limit", "not", "null", "offset", "on",
        "only", "or", "order", "primary", "references", "select", "table", "then", "to", "true",
        "union", "unique", "user", "using", "when", "where", "with",
    ];
    if plain && !RESERVED.contains(&name) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}
