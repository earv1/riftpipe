//! `riftpipe-board.toml`: a board's synced name, at its tree root (LWW like any non-.md file).
//! The pure rules (file name, name cleaning, render/parse) live in core's `sync::board_meta`;
//! this module reads and writes the file.

use std::io::Write;
use std::path::Path;

pub use riftpipe_core::sync::board_meta::{clean_name, parse, render, BOARD_FILE, MAX_NAME};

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
