//! Identifier quoting and PostgreSQL's default object names.
//!
//! Rooq renders every identifier through [`quote_ident`], and names
//! constraints and indexes exactly as PostgreSQL would name them by default
//! ([`pkey_name`], [`fkey_name`], [`index_name`], …), so a schema created by
//! Rooq and one created by hand diff cleanly.
//!
//! This module is not re-exported by the `rooq` facade; reach it as
//! `rooq_types::ident`.
//!
//! # Examples
//!
//! ```
//! use rooq_types::ident::{fkey_name, quote_ident};
//!
//! assert_eq!(quote_ident("books"), "books");
//! assert_eq!(quote_ident("user"), "\"user\""); // reserved keyword
//! assert_eq!(fkey_name("books", &["author_id"]), "books_author_id_fkey");
//! ```

/// The longest identifier PostgreSQL keeps, in bytes (`NAMEDATALEN - 1`).
/// Longer names are truncated by the server.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::{MAX_IDENT_LEN, make_object_name};
///
/// let name = make_object_name(&"a".repeat(40), &"b".repeat(40), "fkey");
/// assert_eq!(name.len(), MAX_IDENT_LEN);
/// ```
pub const MAX_IDENT_LEN: usize = 63;

/// Reserved keywords that must be quoted when used as identifiers
/// (PostgreSQL's "reserved" and "reserved (can be function or type)" categories).
const RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// Quotes an identifier when it is a reserved keyword, has upper case or
/// characters outside `[a-z0-9_]`, or starts with a digit; other names are
/// returned as they are. Embedded double quotes are doubled.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::quote_ident;
///
/// assert_eq!(quote_ident("author_id"), "author_id");
/// assert_eq!(quote_ident("order"), "\"order\"");
/// assert_eq!(quote_ident("Books"), "\"Books\"");
/// assert_eq!(quote_ident("2fa"), "\"2fa\"");
/// ```
pub fn quote_ident(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !RESERVED.contains(&name);
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// `schema.name`, each part quoted when needed (see [`quote_ident`]).
///
/// # Examples
///
/// ```
/// use rooq_types::ident::qualified;
///
/// assert_eq!(qualified("public", "books"), "public.books");
/// assert_eq!(qualified("Sales", "user"), "\"Sales\".\"user\"");
/// ```
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// Quotes a string literal: wraps it in single quotes and doubles embedded
/// single quotes.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::quote_literal;
///
/// assert_eq!(quote_literal("it's"), "'it''s'");
/// ```
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// PostgreSQL's `makeObjectName`: `name1_name2_label`, truncated to
/// [`MAX_IDENT_LEN`] bytes by shortening the longer of the two name parts
/// first (on a character boundary). An empty `name2` gives `name1_label`.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::make_object_name;
///
/// assert_eq!(make_object_name("books", "isbn", "key"), "books_isbn_key");
/// assert_eq!(make_object_name("books", "", "pkey"), "books_pkey");
/// ```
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
    let n1 = truncate_utf8(name1, len1);
    let n2 = truncate_utf8(name2, len2);
    if n2.is_empty() {
        format!("{n1}_{label}")
    } else {
        format!("{n1}_{n2}_{label}")
    }
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Default name of a primary key: `books_pkey`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq_types::ident::pkey_name("books"), "books_pkey");
/// ```
pub fn pkey_name(table: &str) -> String {
    make_object_name(table, "", "pkey")
}

/// Default name of a unique constraint: `books_isbn_key`.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::unique_name;
///
/// assert_eq!(unique_name("books", &["isbn"]), "books_isbn_key");
/// assert_eq!(unique_name("book_genres", &["book_id", "genre_id"]), "book_genres_book_id_genre_id_key");
/// ```
pub fn unique_name(table: &str, columns: &[&str]) -> String {
    make_object_name(table, &columns.join("_"), "key")
}

/// Default name of a foreign key: `books_author_id_fkey`.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::fkey_name;
///
/// assert_eq!(fkey_name("books", &["author_id"]), "books_author_id_fkey");
/// ```
pub fn fkey_name(table: &str, columns: &[&str]) -> String {
    make_object_name(table, &columns.join("_"), "fkey")
}

/// Default name of a check constraint: `books_price_check`, or `books_check`
/// for a table-level check.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::check_name;
///
/// assert_eq!(check_name("books", Some("price")), "books_price_check");
/// assert_eq!(check_name("books", None), "books_check");
/// ```
pub fn check_name(table: &str, column: Option<&str>) -> String {
    make_object_name(table, column.unwrap_or(""), "check")
}

/// Default name of a catalogued `NOT NULL` constraint (PostgreSQL 18 and
/// later): `books_isbn_not_null`.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::not_null_name;
///
/// assert_eq!(not_null_name("books", "isbn"), "books_isbn_not_null");
/// ```
pub fn not_null_name(table: &str, column: &str) -> String {
    make_object_name(table, column, "not_null")
}

/// Default name of an index: `books_author_id_published_in_idx`; for an expression
/// index PostgreSQL uses the function name (`books_lower_idx`). A unique index
/// ends in `_key` instead of `_idx`.
///
/// # Examples
///
/// ```
/// use rooq_types::ident::index_name;
///
/// assert_eq!(index_name("books", &["author_id"], None, false), "books_author_id_idx");
/// assert_eq!(index_name("books", &[], Some("lower(title)"), false), "books_lower_idx");
/// assert_eq!(index_name("books", &["isbn"], None, true), "books_isbn_key");
/// ```
pub fn index_name(table: &str, columns: &[&str], expr: Option<&str>, unique: bool) -> String {
    let label = if unique { "key" } else { "idx" };
    let middle = match expr {
        Some(e) => expression_label(e),
        None => columns.join("_"),
    };
    make_object_name(table, &middle, label)
}

fn expression_label(expr: &str) -> String {
    let ident: String = expr
        .trim_start_matches('(')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if ident.is_empty() {
        "expr".to_string()
    } else {
        ident.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("books"), "books");
        assert_eq!(quote_ident("user"), "\"user\"");
        assert_eq!(quote_ident("Books"), "\"Books\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_literal("it's"), "'it''s'");
    }

    #[test]
    fn default_names() {
        assert_eq!(pkey_name("books"), "books_pkey");
        assert_eq!(unique_name("books", &["isbn"]), "books_isbn_key");
        assert_eq!(fkey_name("books", &["author_id"]), "books_author_id_fkey");
        assert_eq!(
            index_name("books", &["author_id", "published_in"], None, false),
            "books_author_id_published_in_idx"
        );
        assert_eq!(
            index_name("books", &[], Some("lower(title)"), false),
            "books_lower_idx"
        );
        assert_eq!(check_name("books", Some("price")), "books_price_check");
    }

    #[test]
    fn long_names_are_truncated_like_postgres() {
        let table = "a".repeat(40);
        let col = "b".repeat(40);
        let name = fkey_name(&table, &[&col]);
        assert_eq!(name.len(), MAX_IDENT_LEN);
        assert!(name.ends_with("_fkey"));
    }
}
