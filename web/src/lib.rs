//! Browser (wasm) side of riftpipe: the same eg-walker CRDT engine the native CLI
//! runs, plus the browser transports, storage and security around it.
//!
//! This crate targets `wasm32-unknown-unknown` and is **verified headlessly** via
//! `web/test-headless.sh` (`wasm-pack test --headless --chrome`) — the tests run
//! in a real browser engine (no GUI), exercising the actual browser APIs the
//! production app uses. It is excluded from the native workspace.
//!
//! Module map:
//! - [`network`] — peer transports and discovery: the WebRTC data-plane `Link`
//!   and signaling ([`network::webrtc`]), the relay-only iroh link
//!   ([`network::iroh_link`]), the board rendezvous record
//!   ([`network::rendezvous`]) and the gossip mesh ([`network::gossip`]).
//! - [`security`] — invites ([`security::invite`]), the WebAuthn passkey
//!   ceremony ([`security::passkey`]) and secrets sealed at rest.
//! - [`storage`] — OPFS persistence ([`storage::opfs`]), the file API
//!   ([`storage::file`]), the append-only event log ([`storage::events`]),
//!   and the local auto-capture shell ([`storage::capture`]).
//! - [`sync`] — per-file tree sync over a link ([`sync::tree_sync`]) and crash
//!   recovery of interrupted writes.
//! - [`RiftDoc`] (here) — the JS-facing document handle.

use wasm_bindgen::prelude::*;

pub mod network;
/// Opt-in User Timing for the mesh's recovery work.
mod perf;
pub mod security;
pub mod storage;
pub mod sync;
pub mod wake;
pub use network::webrtc::{WebrtcLink, WebrtcSender};
pub use storage::opfs::{opfs_read, opfs_write};


/// JS-facing handle to a riftpipe document — the eg-walker CRDT from
/// [`riftpipe_core`], the *same* engine the native CLI runs. An app creates one
/// per shared doc, feeds it local snapshots (`edit_to`), ships `delta()` bytes to
/// peers over a [`WebrtcLink`], and `merge`s what arrives. All exchanged bytes are
/// opaque CRDT deltas; convergence is guaranteed regardless of order/duplication.
///
/// This is the "library an app can use": `import { RiftDoc } from 'riftpipe-web'`.
#[wasm_bindgen]
pub struct RiftDoc {
    inner: riftpipe_core::file_types::text::EgWalkerText,
    last_sent: Vec<usize>,
}

#[wasm_bindgen]
impl RiftDoc {
    /// Create a document for this agent (a stable per-peer id).
    #[wasm_bindgen(constructor)]
    pub fn new(agent: &str) -> RiftDoc {
        let inner = riftpipe_core::file_types::text::EgWalkerText::new(agent);
        let last_sent = inner.version();
        RiftDoc { inner, last_sent }
    }

    /// Fold a whole new text snapshot into the CRDT (snapshot diff-to-ops). The
    /// pipe philosophy: hand it the new bytes, it derives the ops.
    #[wasm_bindgen(js_name = editTo)]
    pub fn edit_to(&mut self, text: &str) {
        self.inner.edit_to(text);
    }

    /// Current materialized text.
    pub fn content(&self) -> String {
        self.inner.content()
    }

    /// Encode the ops added since the last `delta()` (or since creation) — the
    /// bytes to send a peer. Advances the "last sent" mark.
    pub fn delta(&mut self) -> Vec<u8> {
        let bytes = self.inner.encode_delta(&self.last_sent);
        self.last_sent = self.inner.version();
        bytes
    }

    /// Encode the entire history — to seed a brand-new peer.
    pub fn snapshot(&self) -> Vec<u8> {
        self.inner.encode_full()
    }

    /// Merge a peer's `delta()`/`snapshot()` bytes. Idempotent + order-independent.
    /// Returns `false` if the bytes were a delta whose ancestors we don't hold
    /// (ask the peer for a full snapshot to recover).
    pub fn merge(&mut self, bytes: &[u8]) -> bool {
        self.inner.merge(bytes)
    }

    /// Persist the whole document to OPFS under `name` — the browser's private,
    /// **serverless** filesystem. Survives reloads with no backend.
    pub async fn persist(&self, name: String) -> Result<(), JsValue> {
        opfs_write(&name, &self.inner.encode_full()).await
    }

    /// Load a document for `agent` from OPFS `name`, or a fresh empty one if it
    /// has never been persisted.
    pub async fn load(agent: String, name: String) -> Result<RiftDoc, JsValue> {
        let mut doc = RiftDoc::new(&agent);
        if let Some(bytes) = opfs_read(&name).await? {
            let _ = doc.inner.merge(&bytes);
            doc.last_sent = doc.inner.version();
        }
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    /// **Serverless persistence:** a document round-trips through OPFS — authored,
    /// saved to the browser's private filesystem, then hydrated into a fresh
    /// `RiftDoc` as if the page had reloaded. No backend touched.
    #[wasm_bindgen_test]
    async fn persists_and_reloads_via_opfs() {
        let mut doc = RiftDoc::new("alice");
        doc.edit_to("first line\nsecond line\n");
        doc.persist("riftpipe-test-doc.bin".to_string())
            .await
            .expect("persist to OPFS");

        // Fresh page load: a new doc that hydrates from OPFS.
        let reloaded = RiftDoc::load("alice".to_string(), "riftpipe-test-doc.bin".to_string())
            .await
            .expect("load from OPFS");
        assert_eq!(reloaded.content(), "first line\nsecond line\n");

        // A never-persisted name yields an empty doc, not an error.
        let fresh = RiftDoc::load("bob".to_string(), "riftpipe-no-such-file.bin".to_string())
            .await
            .expect("missing file is ok");
        assert_eq!(fresh.content(), "");
    }
}
