//! `riftpipe query <dir> <table>`: rows (`<table>/<id>/row.toml`) as JSON lines, typed by the
//! `[[table]]` hints in `<dir>/riftpipe.toml`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-query-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn put(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn query(args: &[&str]) -> (String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe")).arg("query").args(args).output().unwrap();
    (String::from_utf8(out.stdout).unwrap(), out.status.code())
}

#[test]
fn query_prints_filtered_sorted_rows_as_json_lines() {
    let d = dir("tickets");
    put(&d, "riftpipe.toml", "[[table]]\nname = \"tickets\"\nfields = { position = \"int\" }\n");
    put(&d, "tickets/a/row.toml", "column = \"Todo\"\nposition = 2\n");
    put(&d, "tickets/b/row.toml", "column = \"Done\"\nposition = 1\n");
    put(&d, "tickets/c/row.toml", "column = \"Todo\"\nposition = 1\n");
    put(&d, "tickets/.h/row.toml", "column = \"Todo\"\nposition = 0\n");
    put(&d, "tickets/d/card.md", "# no row\n");
    let root = d.to_str().unwrap();

    let (out, code) = query(&[root, "tickets", "--where", "column=Todo", "--sort", "position"]);
    assert_eq!(
        out,
        "{\"id\":\"c\",\"fields\":{\"column\":\"Todo\",\"position\":1}}\n{\"id\":\"a\",\"fields\":{\"column\":\"Todo\",\"position\":2}}\n"
    );
    assert_eq!(code, Some(0));

    let (out, code) = query(&[root, "tickets", "--sort", "position", "--desc", "--limit", "1"]);
    assert_eq!(out, "{\"id\":\"a\",\"fields\":{\"column\":\"Todo\",\"position\":2}}\n");
    assert_eq!(code, Some(0));

    let (out, code) = query(&[root, "nope"]);
    assert_eq!((out.as_str(), code), ("", Some(0)), "an unknown table is empty, not an error");

    assert_eq!(query(&[]).1, Some(2), "no args is a usage error");
    assert_eq!(query(&[root, "tickets", "--where", "column"]).1, Some(2), "--where needs field=value");
    assert_eq!(query(&[root, "tickets", "--limit", "x"]).1, Some(2));
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn query_stays_inside_the_board() {
    let d = dir("confine");
    put(&d, "outside/x/row.toml", "secret = 1\n");
    put(&d, "board/riftpipe.toml", "[[table]]\nname = \"escape\"\ndir = \"../outside\"\n");
    let root = d.join("board");
    let root = root.to_str().unwrap();
    for table in ["..", "../outside", "/tmp", ".riftpipe-sync"] {
        let (out, code) = query(&[root, table]);
        assert_eq!((out.as_str(), code), ("", Some(2)), "table {table:?} is refused");
    }
    let (out, code) = query(&[root, "escape"]);
    assert_eq!((out.as_str(), code), ("", Some(1)), "a manifest dir outside the board is refused");
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn query_reports_a_broken_manifest() {
    let d = dir("broken");
    put(&d, "riftpipe.toml", "[[table]\n");
    let (_, code) = query(&[d.to_str().unwrap(), "tickets"]);
    assert_eq!(code, Some(1));
    std::fs::remove_dir_all(&d).ok();
}
