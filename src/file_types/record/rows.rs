//! Rows as documents — read-side helpers for `<root>/<table dir>/<id>/row.toml`
//! (DESIGN.md §17.8). A row's fields file is the flat `key = value` format of
//! [`riftpipe_core::file_types::record`]; `[[table]]` hints in `riftpipe.toml`
//! ([`TableSpec`]) only type the values for queries — they never affect sync,
//! and a value that doesn't fit its hint is still returned (untyped).
//!
//! The TS helper (`npm/src/rows.ts`) mirrors [`decode_value`] and the query
//! order, so `riftpipe query` and a browser app read a row the same way.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::sync::manifest::{FieldType, TableSpec};

/// A row's fields file inside its `<table dir>/<id>/` directory.
pub const ROW_FILE: &str = "row.toml";

/// A row id: 1–64 of `A-Z a-z 0-9 _ -`.
pub fn is_valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_quoted(s: &str) -> bool {
    s.len() >= 2 && s.starts_with('"') && s.ends_with('"')
}

/// The inside of a quoted value with `\\` `\"` `\n` `\r` `\t` unescaped (any other `\x` → `x`).
fn unescape(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_sign(s: &str) -> &str {
    s.strip_prefix(['+', '-']).unwrap_or(s)
}

/// `[+-]?\d+`
fn is_int_literal(s: &str) -> bool {
    digits(strip_sign(s))
}

/// `[+-]?(\d+\.\d*|\.\d+|\d+)([eE][+-]?\d+)?`
fn is_float_literal(s: &str) -> bool {
    let s = strip_sign(s);
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    if exp.is_some_and(|e| !digits(strip_sign(e))) {
        return false;
    }
    match mantissa.split_once('.') {
        Some((int, frac)) => (digits(int) && (frac.is_empty() || digits(frac))) || (int.is_empty() && digits(frac)),
        None => digits(mantissa),
    }
}

fn int_value(s: &str) -> Option<Value> {
    if !is_int_literal(s) {
        return None;
    }
    s.parse::<i64>().ok().map(Value::from)
}

fn float_value(s: &str) -> Option<Value> {
    if !is_float_literal(s) {
        return None;
    }
    let f: f64 = s.parse().ok()?;
    serde_json::Number::from_f64(f).map(Value::Number)
}

/// Decode one raw `row.toml` value (trimmed first). Typed: a value that doesn't fit `ty` is
/// `None`. Untyped, in order: quoted → string; `true`/`false` → bool; an int literal that fits
/// i64 → number (one that doesn't stays the raw string); a float literal → number; else the raw
/// string — so untyped never returns `None`.
pub fn decode_value(raw: &str, ty: Option<FieldType>) -> Option<Value> {
    let s = raw.trim();
    match ty.filter(|t| *t != FieldType::Unknown) {
        Some(FieldType::String) => Some(Value::String(if is_quoted(s) { unescape(&s[1..s.len() - 1]) } else { s.to_string() })),
        Some(FieldType::Int) => int_value(s),
        Some(FieldType::Float) => float_value(s),
        Some(FieldType::Bool) => match s {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        Some(FieldType::Unknown) | None => Some(if is_quoted(s) {
            Value::String(unescape(&s[1..s.len() - 1]))
        } else if s == "true" || s == "false" {
            Value::Bool(s == "true")
        } else if is_int_literal(s) {
            int_value(s).unwrap_or_else(|| Value::String(s.to_string()))
        } else {
            float_value(s).unwrap_or_else(|| Value::String(s.to_string()))
        }),
    }
}

/// A row's fields, typed by `spec`'s hints where they fit (hints never lose data: a misfit is
/// decoded untyped).
pub fn parse_row(bytes: &[u8], spec: &TableSpec) -> BTreeMap<String, Value> {
    riftpipe_core::file_types::record::parse(bytes)
        .into_iter()
        .filter_map(|(k, raw)| {
            let v = decode_value(&raw, spec.fields.get(&k).copied()).or_else(|| decode_value(&raw, None))?;
            Some((k, v))
        })
        .collect()
}

/// One row: its id (the directory name) and decoded fields. Serializes as
/// `{"id":…,"fields":{…}}` — the `riftpipe query` output line.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Row {
    pub id: String,
    pub fields: BTreeMap<String, Value>,
}

/// A table directory that stays inside the board: relative, `/`-separated, every component
/// non-empty and not dot-leading (so no `..`, no hidden or sync-state dirs), no backslash.
pub fn is_confined_dir(rel: &str) -> bool {
    !rel.is_empty() && rel.split('/').all(|c| !c.is_empty() && !c.starts_with('.') && !c.contains('\\'))
}

/// Every row of `spec` under `root`, sorted by id: each `<root>/<dir>/<id>/row.toml` whose `<id>`
/// is valid and not dot-named. A missing table directory is an empty table; a `dir` that isn't
/// [`is_confined_dir`] (absolute, `..`, dot-leading — e.g. from a synced manifest) is an error.
pub fn scan(root: &Path, spec: &TableSpec) -> std::io::Result<Vec<Row>> {
    if !is_confined_dir(spec.dir()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("table dir {:?} must be a relative path inside the board", spec.dir()),
        ));
    }
    let dir = root.join(spec.dir());
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        let row = entry.path().join(ROW_FILE);
        if id.starts_with('.') || !is_valid_id(&id) || !entry.path().is_dir() || !row.is_file() {
            continue;
        }
        let fields = parse_row(&std::fs::read(&row)?, spec);
        rows.push(Row { id, fields });
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(rows)
}

/// A read-only row query: equality filters (on [`field_text`]), an optional sort field, and a limit.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub filters: Vec<(String, String)>,
    pub sort: Option<String>,
    pub desc: bool,
    pub limit: Option<usize>,
}

/// A value as filter/sort text: a string's contents, else its JSON form.
pub fn field_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn compare_values(a: &Value, b: &Value) -> Ordering {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => field_text(a).cmp(&field_text(b)),
    }
}

/// Filter (every `(k, v)`: the field is present and its [`field_text`] is `v`), sort (missing
/// values last in both directions; two numbers compare numerically, else as text; ties by id
/// ascending; `desc` reverses only the present-value order), then limit.
pub fn run_query(rows: Vec<Row>, q: &Query) -> Vec<Row> {
    let mut out: Vec<Row> = rows
        .into_iter()
        .filter(|r| q.filters.iter().all(|(k, v)| r.fields.get(k).is_some_and(|f| field_text(f) == *v)))
        .collect();
    if let Some(key) = &q.sort {
        out.sort_by(|a, b| match (a.fields.get(key), b.fields.get(key)) {
            (Some(x), Some(y)) => {
                let o = compare_values(x, y);
                if q.desc { o.reverse() } else { o }.then_with(|| a.id.cmp(&b.id))
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.id.cmp(&b.id),
        });
    }
    if let Some(n) = q.limit {
        out.truncate(n);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shared with `npm/test/rows.test.mjs` — keep byte-identical.
    const FIXTURE: &str = "done = false\nn = -3\nnote = \"line1\\nline2 \\\"q\\\" \\\\ end\"\nratio = 0.5\nslug = bare-word\n";

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-rows-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn decode_fixture() {
        let untyped = parse_row(FIXTURE.as_bytes(), &TableSpec::new("t"));
        assert_eq!(
            serde_json::to_value(&untyped).unwrap(),
            json!({"done": false, "n": -3, "note": "line1\nline2 \"q\" \\ end", "ratio": 0.5, "slug": "bare-word"})
        );

        let mut spec = TableSpec::new("t");
        spec.fields.insert("n".into(), FieldType::String);
        spec.fields.insert("slug".into(), FieldType::Int);
        spec.fields.insert("ratio".into(), FieldType::Float);
        spec.fields.insert("done".into(), FieldType::Bool);
        let typed = parse_row(FIXTURE.as_bytes(), &spec);
        assert_eq!(typed["n"], json!("-3"), "a string hint keeps the raw text");
        assert_eq!(typed["slug"], json!("bare-word"), "a misfit int hint falls back to untyped");
        assert_eq!(typed["ratio"], json!(0.5));
        assert_eq!(typed["done"], json!(false));

        assert_eq!(decode_value("bare-word", Some(FieldType::Int)), None);
        assert_eq!(decode_value("3", Some(FieldType::Float)), Some(json!(3.0)));
        assert_eq!(decode_value("1.5", Some(FieldType::Int)), None);
        assert_eq!(decode_value("yes", Some(FieldType::Bool)), None);
        assert_eq!(decode_value(" 12 ", None), Some(json!(12)));
        assert_eq!(decode_value(".5e1", None), Some(json!(5.0)));
        assert_eq!(decode_value("1.", None), Some(json!(1.0)));
        assert_eq!(decode_value("1e", None), Some(json!("1e")));
        assert_eq!(decode_value("99999999999999999999", None), Some(json!("99999999999999999999")));
        assert_eq!(decode_value("\"", None), Some(json!("\"")), "a lone quote is not quoted");
        assert_eq!(decode_value("7", Some(FieldType::Unknown)), Some(json!(7)), "an unknown hint is untyped");
    }

    #[test]
    fn valid_ids() {
        assert!(is_valid_id("tk_0a1b-2c"));
        assert!(is_valid_id(&"a".repeat(64)));
        assert!(!is_valid_id(&"a".repeat(65)));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id("a.b"));
        assert!(!is_valid_id("a b"));
    }

    #[test]
    fn scan_skips_dot_invalid_and_rowless_dirs() {
        let root = tmp("scan");
        put(&root, "t/b/row.toml", "x = 2\n");
        put(&root, "t/a/row.toml", "x = 1\n");
        put(&root, "t/.hidden/row.toml", "x = 3\n");
        put(&root, "t/bad.id/row.toml", "x = 4\n");
        put(&root, "t/c/card.md", "no row\n");
        put(&root, "t/row.toml", "x = 5\n");
        let rows = scan(&root, &TableSpec::new("t")).unwrap();
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(rows[0].fields["x"], json!(1));
        assert!(scan(&root, &TableSpec::new("missing")).unwrap().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scan_refuses_dirs_outside_the_board() {
        let root = tmp("confine");
        put(&root, "inner/t/a/row.toml", "x = 1\n");
        for bad in ["/", "/etc", "..", "../t", "inner/../..", ".hidden", "inner/.t", "a//b", "", "a\\b"] {
            let mut spec = TableSpec::new("t");
            spec.dir = Some(bad.into());
            assert!(scan(&root.join("inner"), &spec).is_err(), "{bad:?} must be refused");
        }
        let mut spec = TableSpec::new("t");
        spec.dir = Some("inner/t".into());
        assert_eq!(scan(&root, &spec).unwrap().len(), 1, "a nested relative dir is fine");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn query_filters_sorts_missing_last_and_limits() {
        let row = |id: &str, fields: Value| Row {
            id: id.into(),
            fields: serde_json::from_value(fields).unwrap(),
        };
        let rows = vec![
            row("a", json!({"col": "Todo", "pos": 10})),
            row("b", json!({"col": "Todo", "pos": 9})),
            row("c", json!({"col": "Todo"})),
            row("d", json!({"col": "Done", "pos": 1})),
            row("e", json!({"col": "Todo", "pos": 9})),
        ];
        let ids = |q: &Query| run_query(rows.clone(), q).into_iter().map(|r| r.id).collect::<Vec<_>>();

        let q = Query { filters: vec![("col".into(), "Todo".into())], sort: Some("pos".into()), ..Default::default() };
        assert_eq!(ids(&q), ["b", "e", "a", "c"], "numeric, ties by id, missing last");
        let q = Query { desc: true, ..q };
        assert_eq!(ids(&q), ["a", "b", "e", "c"], "desc reverses present values only");
        let q = Query { limit: Some(1), ..q };
        assert_eq!(ids(&q), ["a"]);
        let q = Query { filters: vec![("pos".into(), "1".into())], ..Default::default() };
        assert_eq!(ids(&q), ["d"], "filters compare field text");
        let q = Query { sort: Some("col".into()), ..Default::default() };
        assert_eq!(ids(&q), ["d", "a", "b", "c", "e"], "text sort");
    }
}
