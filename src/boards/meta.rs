//! `riftpipe-board.toml`: a board's synced name, at its tree root (LWW like any non-.md file).

use std::io::Write;
use std::path::Path;

pub const BOARD_FILE: &str = "riftpipe-board.toml";
pub const MAX_NAME: usize = 80;

/// Trim, collapse whitespace runs to one space; Err on empty or > MAX_NAME chars.
pub fn clean_name(raw: &str) -> Result<String, String> {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return Err("a board needs a name".to_string());
    }
    if cleaned.chars().count() > MAX_NAME {
        return Err(format!("a board name has at most {MAX_NAME} characters"));
    }
    Ok(cleaned)
}

/// `name = "<toml basic string>"\n` (use `toml::Value::String(name).to_string()` for the quoting).
pub fn render(name: &str) -> String {
    format!("name = {}\n", toml::Value::String(name.to_string()))
}

/// The `name` string of a TOML text; None when unparseable, missing, not a string, or blank.
pub fn parse(text: &str) -> Option<String> {
    let table = text.parse::<toml::Table>().ok()?;
    let name = table.get("name")?.as_str()?;
    if name.trim().is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// `parse` of `<dir>/riftpipe-board.toml`, None if absent.
pub fn read_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(BOARD_FILE)).ok()?;
    parse(&text)
}

/// Write `<dir>/riftpipe-board.toml` with `name` unless the file exists. Returns whether it wrote.
pub fn write_name_if_absent(dir: &Path, name: &str) -> std::io::Result<bool> {
    write_if_absent(&dir.join(BOARD_FILE), &render(name))
}

/// Seed the same title and columns as the web's `boardMd(name, DEFAULT_COLUMNS)`.
pub fn write_board_md_if_absent(dir: &Path, name: &str) -> std::io::Result<bool> {
    write_if_absent(
        &dir.join("board.md"),
        // Keep the columns in sync with DEFAULT_COLUMNS in riftboard's src/boardFormat.ts (github.com/earv1/riftboard).
        &format!("# {name}\n\n- Todo\n- Doing\n- Done\n"),
    )
}

fn write_if_absent(path: &Path, text: &str) -> std::io::Result<bool> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            file.write_all(text.as_bytes())?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_parse_round_trip() {
        for name in ["riftpipe", r#"Client "X""#, r"a\b"] {
            let rendered = render(name);
            assert_eq!(parse(&rendered).as_deref(), Some(name), "rendered: {rendered}");
        }
    }

    #[test]
    fn parse_ts_format_with_comment() {
        assert_eq!(parse(r#"name = "B" # c"#).as_deref(), Some("B"));
    }

    #[test]
    fn parse_invalid_or_blank_returns_none() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("name = 3"), None);
        assert_eq!(parse(r#"name = "   ""#), None);
        assert_eq!(parse("other = \"x\""), None);
        assert_eq!(parse("not valid toml = ["), None);
    }

    #[test]
    fn clean_name_trims_and_validates() {
        assert_eq!(clean_name("  My   Board\n").unwrap(), "My Board");
        assert!(clean_name("   \n\t ").is_err());
        assert!(clean_name(&"a".repeat(MAX_NAME)).is_ok());
        assert!(clean_name(&"a".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn write_name_if_absent_writes_once() {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-boards-meta-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(write_name_if_absent(&dir, "alpha").unwrap());
        assert_eq!(read_name(&dir).as_deref(), Some("alpha"));
        assert!(!write_name_if_absent(&dir, "beta").unwrap());
        assert_eq!(read_name(&dir).as_deref(), Some("alpha"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
