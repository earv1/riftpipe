//! Re-exports the [`SyncStrategy`] trait and [`Kind`] enum from
//! [`riftpipe_core::file_types::strategy`], plus a native CLI [`build`] helper
//! that wraps [`Kind::Image`] with one-time stderr warnings for undecodable PNGs.

pub use riftpipe_core::file_types::strategy::{Kind, SyncStrategy};

/// Construct the native CLI sync strategy for `kind`, bound to `name`.
///
/// Delegates to [`Kind::build`] for pure strategies and wraps [`Kind::Image`]
/// with [`crate::file_types::binary::image::ImageSyncer`] so undecodable PNG
/// transitions log a one-time warning to stderr.
pub fn build(kind: Kind, name: &str) -> Box<dyn SyncStrategy> {
    match kind {
        Kind::Image => Box::new(crate::file_types::binary::image::ImageSyncer::new(name)),
        other => other.build(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_round_trips_as_kebab_case_json() {
        assert_eq!(serde_json::to_string(&Kind::TextCrdt).unwrap(), r#""text-crdt""#);
        assert_eq!(serde_json::from_str::<Kind>(r#""wal-db""#).unwrap(), Kind::WalDb);
        assert_eq!(serde_json::from_str::<Kind>(r#""lww-record""#).unwrap(), Kind::LwwRecord);
    }

    #[test]
    fn native_build_returns_requested_kind() {
        assert_eq!(build(Kind::TextCrdt, "x").kind(), Kind::TextCrdt);
        assert_eq!(build(Kind::RsyncFile, "x").kind(), Kind::RsyncFile);
        assert_eq!(build(Kind::WalDb, "x").kind(), Kind::WalDb);
        assert_eq!(build(Kind::Image, "x").kind(), Kind::Image);
        assert_eq!(build(Kind::LwwRecord, "x").kind(), Kind::LwwRecord);
    }
}
