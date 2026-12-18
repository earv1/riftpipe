//! Workspace manifest (`riftpipe.toml`) — re-exports pure parsing and glob
//! matching from [`riftpipe_core::file_types::manifest`], plus [`load_or_default`]
//! for reading a manifest from disk.

pub use riftpipe_core::file_types::manifest::{
    glob_match, BackingChoice, FieldType, Manifest, Rule, TableSpec,
};

/// Load `riftpipe.toml` from `path`; fall back to the default manifest
/// (all-rsync) if it's missing. A present-but-broken file is a hard error.
pub fn load_or_default(path: &std::path::Path) -> Result<Manifest, String> {
    match std::fs::read_to_string(path) {
        Ok(src) => Manifest::parse(&src).map_err(|e| format!("{}: {e}", path.display())),
        Err(_) => Ok(Manifest::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_types::strategy::Kind;

    #[test]
    fn missing_manifest_defaults_to_rsync() {
        let m = load_or_default(std::path::Path::new("/no/such/riftpipe.toml")).unwrap();
        assert_eq!(m.kind_for("anything.xyz"), Kind::RsyncFile);
    }

    #[test]
    fn example_manifest_routes_rows_to_lww_record() {
        let m = Manifest::parse(include_str!("../../riftpipe.toml")).unwrap();
        assert_eq!(m.kind_for("contacts/c1/row.toml"), Kind::LwwRecord);
        assert!(m.tables.is_empty(), "the example's [[table]] is commented out");
    }
}
