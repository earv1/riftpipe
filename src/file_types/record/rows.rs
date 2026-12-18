//! Rows as documents — thin `std::fs` + JSON CLI adapter over
//! [`riftpipe_core::file_types::record::rows`].
//!
//! Pure decoding, filtering, and sorting live in `riftpipe-core` (free of
//! `std::fs` and `serde_json`). This module adds the filesystem directory walk
//! ([`scan`]) and JSON value conversion ([`to_json_value`]) for `riftpipe query`.

use std::path::Path;

pub use riftpipe_core::file_types::record::rows::{
    decode_value, field_text, is_confined_dir, is_valid_id, parse_row, query_rows,
    query_rows as run_query, Query, RowRecord, RowRecord as Row, RowValue, ROW_FILE,
};

use crate::sync::manifest::TableSpec;

/// Convert a core [`RowValue`] to a [`serde_json::Value`].
pub fn to_json_value(v: &RowValue) -> serde_json::Value {
    match v {
        RowValue::Null => serde_json::Value::Null,
        RowValue::Bool(b) => serde_json::Value::Bool(*b),
        RowValue::Int(i) => serde_json::Value::from(*i),
        RowValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        RowValue::Str(s) => serde_json::Value::String(s.clone()),
        RowValue::List(items) => serde_json::Value::Array(items.iter().map(to_json_value).collect()),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert_eq!(rows[0].fields["x"], RowValue::Int(1));
        assert_eq!(to_json_value(&rows[0].fields["x"]), json!(1));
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
    fn row_serializes_to_expected_json_line() {
        let raw = "done = false\nn = -3\nnote = \"line1\\nline2 \\\"q\\\" \\\\ end\"\nratio = 0.5\nslug = bare-word\n";
        let row = Row { id: "r1".into(), fields: parse_row(raw.as_bytes(), &TableSpec::new("t")) };
        let parsed: serde_json::Value = serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(
            parsed,
            json!({
                "id": "r1",
                "fields": {
                    "done": false,
                    "n": -3,
                    "note": "line1\nline2 \"q\" \\ end",
                    "ratio": 0.5,
                    "slug": "bare-word",
                }
            })
        );
    }
}
