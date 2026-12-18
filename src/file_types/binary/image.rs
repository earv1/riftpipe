//! Native CLI wrapper over [`riftpipe_core::file_types::binary::image::ImageSyncer`]
//! that prints a one-time stderr warning when a file becomes an undecodable PNG
//! (and a recovery message when it decodes again).

use riftpipe_core::file_types::binary::image::ImageSyncer as CoreImageSyncer;

use crate::file_types::strategy::{Kind, SyncStrategy};

pub struct ImageSyncer {
    name: String,
    inner: CoreImageSyncer,
}

impl ImageSyncer {
    pub fn new(name: &str) -> Self {
        Self { name: name.to_string(), inner: CoreImageSyncer::new(name) }
    }
}

impl SyncStrategy for ImageSyncer {
    fn kind(&self) -> Kind {
        self.inner.kind()
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        let was_undecodable = self.inner.is_undecodable();
        let changed = self.inner.observe(current);
        let now_undecodable = self.inner.is_undecodable();
        if now_undecodable && !was_undecodable {
            eprintln!(
                "[riftpipe] {}: not a decodable PNG (≤16384 px a side, ≤16.7 MP, not animated) — not synced; \
                 peers' edits won't overwrite it until it decodes again",
                self.name
            );
        } else if !now_undecodable && was_undecodable {
            eprintln!("[riftpipe] {}: a decodable PNG again — syncing", self.name);
        }
        changed
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        self.inner.push_delta()
    }

    fn state_vector(&self) -> Vec<u8> {
        self.inner.state_vector()
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        self.inner.delta_since(theirs)
    }

    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        self.inner.merge(delta)
    }

    fn fingerprint(&self) -> [u8; 32] {
        self.inner.fingerprint()
    }
}
