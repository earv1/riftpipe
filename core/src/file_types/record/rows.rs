//! Rows as documents — pure read-side helpers for `<root>/<table dir>/<id>/row.toml`
//! (DESIGN.md §17.8). A row's fields file is the flat `key = value` format of
//! [`crate::file_types::record`]; `[[table]]` hints in `riftpipe.toml`
//! ([`TableSpec`]) only type the values for queries — they never affect sync,
//! and a value that doesn't fit its hint is still returned (untyped).
//!
//! The TS helper (`npm/src/rows.ts`) mirrors [`decode_value`] and the query
//! order, so `riftpipe query` and a browser app read a row the same way.
//!
//! Pure, sans-I/O, and free of `serde_json`: values are represented by
//! [`RowValue`] (which derives `serde::Serialize` with `#[serde(untagged)]` so
//! callers with `serde_json` serialize rows directly as JSON lines).

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::Serialize;

use crate::file_types::manifest::{FieldType, TableSpec};

/// A row's fields file inside its `<table dir>/<id>/` directory.
pub const ROW_FILE: &str = "row.toml";

/// A row id: 1–64 of `A-Z a-z 0-9 _ -`.
pub fn is_valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A table directory that stays inside the board: relative, `/`-separated, every component
/// non-empty and not dot-leading (so no `..`, no hidden or sync-state dirs), no backslash.
pub fn is_confined_dir(rel: &str) -> bool {
    !rel.is_empty() && rel.split('/').all(|c| !c.is_empty() && !c.starts_with('.') && !c.contains('\\'))
}

/// A decoded field value in a `row.toml` record, independent of `serde_json::Value`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RowValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<RowValue>),
}

impl RowValue {
    /// Numeric value as `f64` for numeric sorting (`Int` or `Float`).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            RowValue::Int(i) => Some(*i as f64),
            RowValue::Float(f) => Some(*f),
            _ => None,
        }
    }
}

/// One row: its id (the directory name) and decoded fields. Serializes as
/// `{"id":…,"fields":{…}}` — the `riftpipe query` output line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RowRecord {
    pub id: String,
    pub fields: BTreeMap<String, RowValue>,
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

fn int_value(s: &str) -> Option<RowValue> {
    if !is_int_literal(s) {
        return None;
    }
    s.parse::<i64>().ok().map(RowValue::Int)
}

fn float_value(s: &str) -> Option<RowValue> {
    if !is_float_literal(s) {
        return None;
    }
    let f: f64 = s.parse().ok()?;
    f.is_finite().then_some(RowValue::Float(f))
}

/// Decode one raw `row.toml` value (trimmed first). Typed: a value that doesn't fit `ty` is
/// `None`. Untyped, in order: quoted → string; `true`/`false` → bool; an int literal that fits
/// i64 → int (one that doesn't stays the raw string); a finite float literal → float; else the
/// raw string — so untyped never returns `None`.
pub fn decode_value(raw: &str, ty: Option<FieldType>) -> Option<RowValue> {
    let s = raw.trim();
    match ty.filter(|t| *t != FieldType::Unknown) {
        Some(FieldType::String) => Some(RowValue::Str(if is_quoted(s) {
            unescape(&s[1..s.len() - 1])
        } else {
            s.to_string()
        })),
        Some(FieldType::Int) => int_value(s),
        Some(FieldType::Float) => float_value(s),
        Some(FieldType::Bool) => match s {
            "true" => Some(RowValue::Bool(true)),
            "false" => Some(RowValue::Bool(false)),
            _ => None,
        },
        Some(FieldType::Unknown) | None => Some(if is_quoted(s) {
            RowValue::Str(unescape(&s[1..s.len() - 1]))
        } else if s == "true" || s == "false" {
            RowValue::Bool(s == "true")
        } else if is_int_literal(s) {
            int_value(s).unwrap_or_else(|| RowValue::Str(s.to_string()))
        } else {
            float_value(s).unwrap_or_else(|| RowValue::Str(s.to_string()))
        }),
    }
}

/// A row's fields, typed by `spec`'s hints where they fit (hints never lose data: a misfit is
/// decoded untyped).
pub fn parse_row(bytes: &[u8], spec: &TableSpec) -> BTreeMap<String, RowValue> {
    crate::file_types::record::parse(bytes)
        .into_iter()
        .filter_map(|(k, raw)| {
            let v = decode_value(&raw, spec.fields.get(&k).copied()).or_else(|| decode_value(&raw, None))?;
            Some((k, v))
        })
        .collect()
}

/// A read-only row query: equality filters (on [`field_text`]), an optional sort field, and a limit.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub filters: Vec<(String, String)>,
    pub sort: Option<String>,
    pub desc: bool,
    pub limit: Option<usize>,
}

fn format_float(f: f64) -> String {
    let s = f.to_string();
    if !s.contains('.') && !s.contains(['e', 'E']) {
        format!("{s}.0")
    } else {
        s
    }
}

fn format_json_value(v: &RowValue) -> String {
    match v {
        RowValue::Null => "null".into(),
        RowValue::Bool(b) => b.to_string(),
        RowValue::Int(i) => i.to_string(),
        RowValue::Float(f) => format_float(*f),
        RowValue::Str(s) => {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\x08' => out.push_str("\\b"),
                    '\x0c' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        let b = c as u8;
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        out.push_str("\\u00");
                        out.push(HEX[(b >> 4) as usize] as char);
                        out.push(HEX[(b & 0x0f) as usize] as char);
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        RowValue::List(items) => {
            let inner: Vec<String> = items.iter().map(format_json_value).collect();
            format!("[{}]", inner.join(","))
        }
    }
}

/// A value as filter/sort text: a string's contents, else its JSON form.
pub fn field_text(v: &RowValue) -> String {
    match v {
        RowValue::Str(s) => s.clone(),
        other => format_json_value(other),
    }
}

fn compare_values(a: &RowValue, b: &RowValue) -> Ordering {
    match (a, b) {
        (RowValue::Int(x), RowValue::Int(y)) => x.cmp(y),
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            _ => field_text(a).cmp(&field_text(b)),
        },
    }
}

/// Filter (every `(k, v)`: the field is present and its [`field_text`] is `v`), sort (missing
/// values last in both directions; two numbers compare numerically, else as text; ties by id
/// ascending; `desc` reverses only the present-value order), then limit.
pub fn query_rows(rows: Vec<RowRecord>, q: &Query) -> Vec<RowRecord> {
    let mut out: Vec<RowRecord> = rows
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

    /// Shared with `npm/test/rows.test.mjs` — keep byte-identical.
    const FIXTURE: &str = "done = false\nn = -3\nnote = \"line1\\nline2 \\\"q\\\" \\\\ end\"\nratio = 0.5\nslug = bare-word\n";

    #[test]
    fn decode_fixture() {
        let untyped = parse_row(FIXTURE.as_bytes(), &TableSpec::new("t"));
        assert_eq!(untyped.get("done"), Some(&RowValue::Bool(false)));
        assert_eq!(untyped.get("n"), Some(&RowValue::Int(-3)));
        assert_eq!(untyped.get("note"), Some(&RowValue::Str("line1\nline2 \"q\" \\ end".into())));
        assert_eq!(untyped.get("ratio"), Some(&RowValue::Float(0.5)));
        assert_eq!(untyped.get("slug"), Some(&RowValue::Str("bare-word".into())));

        let mut spec = TableSpec::new("t");
        spec.fields.insert("n".into(), FieldType::String);
        spec.fields.insert("slug".into(), FieldType::Int);
        spec.fields.insert("ratio".into(), FieldType::Float);
        spec.fields.insert("done".into(), FieldType::Bool);
        let typed = parse_row(FIXTURE.as_bytes(), &spec);
        assert_eq!(typed["n"], RowValue::Str("-3".into()), "a string hint keeps the raw text");
        assert_eq!(typed["slug"], RowValue::Str("bare-word".into()), "a misfit int hint falls back to untyped");
        assert_eq!(typed["ratio"], RowValue::Float(0.5));
        assert_eq!(typed["done"], RowValue::Bool(false));

        assert_eq!(decode_value("bare-word", Some(FieldType::Int)), None);
        assert_eq!(decode_value("3", Some(FieldType::Float)), Some(RowValue::Float(3.0)));
        assert_eq!(decode_value("1.5", Some(FieldType::Int)), None);
        assert_eq!(decode_value("yes", Some(FieldType::Bool)), None);
        assert_eq!(decode_value(" 12 ", None), Some(RowValue::Int(12)));
        assert_eq!(decode_value(".5e1", None), Some(RowValue::Float(5.0)));
        assert_eq!(decode_value("1.", None), Some(RowValue::Float(1.0)));
        assert_eq!(decode_value("1e", None), Some(RowValue::Str("1e".into())));
        assert_eq!(decode_value("99999999999999999999", None), Some(RowValue::Str("99999999999999999999".into())));
        assert_eq!(decode_value("\"", None), Some(RowValue::Str("\"".into())), "a lone quote is not quoted");
        assert_eq!(decode_value("7", Some(FieldType::Unknown)), Some(RowValue::Int(7)), "an unknown hint is untyped");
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
    fn confined_dirs() {
        for bad in ["/", "/etc", "..", "../t", "inner/../..", ".hidden", "inner/.t", "a//b", "", "a\\b"] {
            assert!(!is_confined_dir(bad), "{bad:?} must be refused");
        }
        assert!(is_confined_dir("t"));
        assert!(is_confined_dir("inner/t"));
    }

    #[test]
    fn query_filters_sorts_missing_last_and_limits() {
        let row = |id: &str, pairs: Vec<(&str, RowValue)>| RowRecord {
            id: id.into(),
            fields: pairs.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        };
        let rows = vec![
            row("a", vec![("col", RowValue::Str("Todo".into())), ("pos", RowValue::Int(10))]),
            row("b", vec![("col", RowValue::Str("Todo".into())), ("pos", RowValue::Int(9))]),
            row("c", vec![("col", RowValue::Str("Todo".into()))]),
            row("d", vec![("col", RowValue::Str("Done".into())), ("pos", RowValue::Int(1))]),
            row("e", vec![("col", RowValue::Str("Todo".into())), ("pos", RowValue::Int(9))]),
        ];
        let ids = |q: &Query| query_rows(rows.clone(), q).into_iter().map(|r| r.id).collect::<Vec<_>>();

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

    #[test]
    fn field_text_formats_floats_and_values_consistently() {
        assert_eq!(field_text(&RowValue::Float(3.0)), "3.0");
        assert_eq!(field_text(&RowValue::Float(0.5)), "0.5");
        assert_eq!(field_text(&RowValue::Int(-3)), "-3");
        assert_eq!(field_text(&RowValue::Bool(false)), "false");
        assert_eq!(field_text(&RowValue::Str("hi".into())), "hi");
        assert_eq!(field_text(&RowValue::Null), "null");
    }
}
