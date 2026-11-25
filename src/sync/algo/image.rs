//! Image sync (DESIGN.md §17.4) — IMPLEMENTED.
//!
//! Adapts `riftpipe_core::image::TileImage` (a 64×64 per-tile last-writer-wins
//! PNG merge; see its module docs for the model) to the [`SyncStrategy`] seam.
//! PNG only: APNG and anything the codec can't decode within its size limits
//! just doesn't sync — `observe` and `merge` both report no change, and a
//! local edit prints a one-time warning (see `observe` below). Ancillary PNG
//! chunks (tEXt, iCCP, gAMA, pHYs) are dropped on every re-encode; this is a
//! documented limit, not a bug. JPEG and WebP stay on whole-file rsync/LWW.

use riftpipe_core::image::TileImage;

use crate::sync::strategy::{Kind, SyncStrategy};

pub struct ImageSyncer {
    name: String,
    img: TileImage,
    /// Printed at most once per syncer: an undecodable PNG is skipped, not an
    /// error on every scan.
    warned: bool,
}

impl ImageSyncer {
    pub fn new(name: &str) -> Self {
        Self { name: name.to_string(), img: TileImage::new(), warned: false }
    }
}

impl SyncStrategy for ImageSyncer {
    fn kind(&self) -> Kind {
        Kind::Image
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        let changed = self.img.observe(current);
        if !changed && !current.is_empty() && riftpipe_core::image::decode_rgba(current).is_none() && !self.warned {
            eprintln!(
                "[riftpipe] {}: not a decodable PNG (≤16384 px a side, ≤16.7 MP, not animated) — the image strategy skips it",
                self.name
            );
            self.warned = true;
        }
        changed
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        self.img.take_push()
    }

    fn state_vector(&self) -> Vec<u8> {
        self.img.sv()
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        self.img.delta_since(theirs)
    }

    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        let before = self.img.fingerprint();
        if self.img.merge(delta) && self.img.fingerprint() != before && !self.img.is_empty() {
            Some(self.img.materialize())
        } else {
            None
        }
    }

    fn fingerprint(&self) -> [u8; 32] {
        self.img.fingerprint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sync both ways until stable (mirrors `lww_record.rs`'s heartbeat
    /// reconcile loop).
    fn reconcile(a: &mut ImageSyncer, b: &mut ImageSyncer) {
        for _ in 0..2 {
            if let Some(d) = a.delta_since(&b.state_vector()) {
                b.merge(&d);
            }
            if let Some(d) = b.delta_since(&a.state_vector()) {
                a.merge(&d);
            }
        }
    }

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut px = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for _ in 0..(w as usize * h as usize) {
            px.extend_from_slice(&c);
        }
        riftpipe_core::image::encode_rgba(w, h, &px)
    }

    fn solid_with_tile(w: u32, h: u32, base: [u8; 4], x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 4]) -> Vec<u8> {
        let mut px = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for _ in 0..(w as usize * h as usize) {
            px.extend_from_slice(&base);
        }
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = (((y * w) + x) * 4) as usize;
                px[idx..idx + 4].copy_from_slice(&c);
            }
        }
        riftpipe_core::image::encode_rgba(w, h, &px)
    }

    /// Concurrent edits to different tiles both survive (mirrors the
    /// `lww_record.rs` "different keys" property, but for tiles).
    #[test]
    fn two_syncers_merge_different_tiles() {
        let mut a = ImageSyncer::new("pic.png");
        let mut b = ImageSyncer::new("pic.png");
        let base = solid(128, 128, [255, 255, 255, 255]);
        a.observe(&base);
        b.observe(&base);
        reconcile(&mut a, &mut b);

        let a_edit = solid_with_tile(128, 128, [255, 255, 255, 255], 0, 0, 64, 64, [255, 0, 0, 255]);
        a.observe(&a_edit);
        let b_edit = solid_with_tile(128, 128, [255, 255, 255, 255], 64, 64, 128, 128, [0, 0, 255, 255]);
        b.observe(&b_edit);
        reconcile(&mut a, &mut b);

        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    /// A duplicate delta changes no bytes, so `merge` reports `None`.
    #[test]
    fn merge_returns_bytes_only_when_pixels_change() {
        let mut a = ImageSyncer::new("pic.png");
        let mut b = ImageSyncer::new("pic.png");
        let base = solid(64, 64, [1, 2, 3, 255]);
        a.observe(&base);
        let d = a.push_delta().expect("dirty tile to push");
        assert!(b.merge(&d).is_some());
        assert!(b.merge(&d).is_none(), "duplicate delta is a no-op");
    }

    /// Junk input never changes state (and never panics); the advert still
    /// parses afterwards.
    #[test]
    fn undecodable_input_is_skipped() {
        let mut a = ImageSyncer::new("pic.png");
        assert!(!a.observe(b"not a png"));
        assert!(TileImage::parse_sv(&a.state_vector()).is_some());
    }

    /// `kind()` and `fingerprint()` match `core::image::TileImage` directly,
    /// and a fresh syncer's state is deterministic (needed by folder mode's
    /// empty-file handling, which compares a fresh replica's advert/fingerprint
    /// across restarts).
    #[test]
    fn kind_and_fingerprint_match_core() {
        let a = ImageSyncer::new("x.png");
        assert_eq!(a.kind(), Kind::Image);
        assert_eq!(a.fingerprint(), TileImage::new().fingerprint());
        assert_eq!(a.fingerprint(), *blake3::hash(b"").as_bytes());

        let b = ImageSyncer::new("x.png");
        assert_eq!(a.state_vector(), b.state_vector());
        assert_eq!(a.fingerprint(), b.fingerprint());
    }
}
