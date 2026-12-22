use std::collections::HashMap;
use std::path::Path;

use riftpipe_core::security::auth_store::AuthState;
use riftpipe_core::security::epoch::EpochAnnounce;
use riftpipe_core::security::identity::TrustEntry;
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::valid_text_path;
use riftpipe_core::sync::{is_text_path, is_wal_path, Change, DurableKind, DurablePath};

use crate::sync::control::is_canonical_name;
use crate::sync::recovery;

use super::auth::REQUEST_INBOX_CAP;
use super::fs_watch::{escapes, hidden, now_ms, record_path};
use super::TreePeer;

/// Most new join requests deposited during a single server wake session.
pub const WAKE_DEPOSIT_CAP_PER_SESSION: usize = 4;

/// Most new join requests accepted from a single caller EndpointId per server wake session.
pub const WAKE_DEPOSIT_CAP_PER_CALLER: usize = 1;

/// Snapshot of a `TreePeer`'s durable state exported for `BoardBundleV1` persistence.
#[derive(Clone, Debug)]
pub struct BundleSnapshot {
    pub claimed: bool,
    pub auth_caught_up: bool,
    pub inbox_overflow: bool,
    pub durable_paths: Vec<DurablePath>,
    pub files: Vec<(String, Vec<u8>)>,
    pub trust: Vec<TrustEntry>,
    pub epochs: Vec<EpochAnnounce>,
    pub pending_requests: Vec<(JoinRequest, u64)>,
}

impl TreePeer {
    /// Export durable `Syncer`, `TrustLog`, `EpochBook`, and pending `JoinRequest` state
    /// for `BoardBundleV1` persistence.
    pub fn export_bundle_state(&self) -> BundleSnapshot {
        let pending_requests = self
            .auth
            .pending_requests()
            .iter()
            .map(|p| (p.request.clone(), p.received_ms))
            .collect();
        BundleSnapshot {
            claimed: self.auth.claimed_hint() || self.auth.founder().is_some(),
            auth_caught_up: self.auth.is_auth_caught_up(),
            inbox_overflow: self.auth.inbox_overflow() && !self.auth.pending_requests().is_empty(),
            durable_paths: self.syncer.all_durable(),
            files: self.syncer.materialize_files(),
            trust: self.auth.trust_entries().to_vec(),
            epochs: self.auth.epoch_announces().to_vec(),
            pending_requests,
        }
    }

    /// Restore `Syncer`, `TrustLog`, `EpochBook`, `requests`, and `inbox_overflow` from a
    /// validated `BoardBundleV1`, preserving large-file `BlobManifest` entries whose bytes
    /// were hydrated from [`crate::server::blob_store::ServerBoardBlobStore`].
    pub fn restore_bundle_state(&mut self, bundle: &crate::server::bundle::BoardBundleV1) {
        self.restore_bundle_state_with_blobs(bundle, &HashMap::new());
    }

    /// Restore `Syncer`, `TrustLog`, `EpochBook`, `requests`, and `inbox_overflow` from a
    /// validated `BoardBundleV1`, restoring any large-file `Lww`/`LwwReborn` durable records
    /// present in `hydrated_blobs` via `Syncer::restore_blob_manifest` instead of tombstoning them.
    pub fn restore_bundle_state_with_blobs(
        &mut self,
        bundle: &crate::server::bundle::BoardBundleV1,
        hydrated_blobs: &HashMap<
            riftpipe_core::sync::blob::BlobHash,
            (std::path::PathBuf, riftpipe_core::sync::blob::BlobManifest),
        >,
    ) {
        let _ = self.auth.set_claimed_hint(bundle.claimed);
        let _ = self.auth.set_auth_caught_up(bundle.auth_caught_up);
        self.auth.restore_state(AuthState {
            trust: bundle.trust.clone(),
            epochs: bundle.epochs.clone(),
        });

        let ts_now = now_ms();
        let file_map: HashMap<&str, &[u8]> = bundle
            .files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        for rec in &bundle.durable_paths {
            if matches!(
                rec.kind,
                DurableKind::Text { .. } | DurableKind::TextReborn { .. }
            ) {
                let _ = self.syncer.import_committed_text(rec);
            } else {
                let file = file_map.get(rec.path.as_str()).copied();
                if file.is_none() {
                    if let Some((_, manifest)) = hydrated_blobs.get(&rec.disk) {
                        match &rec.kind {
                            DurableKind::Lww { version } => {
                                if self.syncer.restore_blob_manifest(
                                    &rec.path,
                                    *version,
                                    Vec::new(),
                                    manifest.clone(),
                                ) {
                                    continue;
                                }
                            }
                            DurableKind::LwwReborn {
                                version,
                                superseded,
                            } if self.syncer.restore_blob_manifest(
                                &rec.path,
                                *version,
                                superseded.clone(),
                                manifest.clone(),
                            ) =>
                            {
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                self.syncer.restore(rec.clone(), file, ts_now);
            }
        }
        for (path, bytes) in &bundle.files {
            if is_wal_path(path) {
                self.syncer.wal_observe(path, &String::from_utf8_lossy(bytes));
            }
        }

        self.auth.restore_pending_requests(&bundle.pending_requests, bundle.inbox_overflow);
        self.auth.set_last_mode(self.auth.mode());
    }

    /// Materialize the currently restored `Syncer` state (durable records and checkout files)
    /// into a fresh scratch directory `dir` so text recovery (`hydrate_text`, `text_observation`)
    /// and non-text merge paths observe the committed state already loaded in memory.
    pub fn materialize_bundle_dir(&mut self, dir: &Path) -> std::io::Result<()> {
        let records = self.records_dir(dir);
        for rec in self.syncer.all_durable() {
            let path = rec.path.as_str();
            if escapes(path) || hidden(path) {
                continue;
            }
            if is_text_path(path) {
                if !valid_text_path(path) {
                    continue;
                }
                let encoded = postcard::to_allocvec(&rec)
                    .map_err(|e| recovery::storage_error(format!("encode durable record: {e}")))?;
                recovery::write_private(&record_path(&records, path), &encoded)?;
                match self.syncer.current_path_write(path).change {
                    Some(Change::Write { bytes, .. }) => {
                        let full = recovery::tree_path(dir, path)?;
                        super::atomic::atomic_write(&full, &bytes)?;
                        self.note_installed(path, std::str::from_utf8(&bytes).ok());
                    }
                    _ => {
                        self.note_installed(path, None);
                    }
                }
            } else if !is_wal_path(path) {
                let encoded = postcard::to_allocvec(&rec)
                    .map_err(|e| recovery::storage_error(format!("encode durable record: {e}")))?;
                recovery::write_private(&record_path(&records, path), &encoded)?;
            }
        }
        for (path, bytes) in self.syncer.materialize_files() {
            if escapes(&path) || hidden(&path) || is_text_path(&path) {
                continue;
            }
            let full = dir.join(&path);
            super::atomic::atomic_write(&full, &bytes)?;
            let meta = std::fs::metadata(&full).ok();
            self.set_seen_stat(&path, meta.as_ref());
            self.seen.insert(path, *blake3::hash(&bytes).as_bytes());
        }
        Ok(())
    }

    /// Server-mode bounded `JoinRequest` deposit: enforces at most
    /// [`WAKE_DEPOSIT_CAP_PER_SESSION`] (4) new deposits per wake session and
    /// [`WAKE_DEPOSIT_CAP_PER_CALLER`] (1) per caller `EndpointId` per wake before
    /// delegating to [`ingest_request`](Self::ingest_request). Sets `inbox_overflow = true`
    /// on a full inbox and clears it only when `self.requests` becomes empty.
    pub fn ingest_request_limited(
        &mut self,
        req: JoinRequest,
        from_endpoint: [u8; 32],
        dir: &Path,
        wake_deposits: &mut HashMap<[u8; 32], usize>,
        total_deposits: &mut usize,
    ) {
        if self.auth.epochs().is_none() || !is_canonical_name(&req.name) || !req.verify() {
            return;
        }
        // Authorized peers (or self) never consume an unapproved join-request deposit slot,
        // though we still let `ingest_request` teach the epoch book their wrap key.
        if self.auth.trust().is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            self.ingest_request(req, dir);
            return;
        }
        if self.auth.pending_requests().iter().any(|r| r.request.device_id == req.device_id) {
            self.ingest_request(req, dir);
            return;
        }
        let caller_count = wake_deposits.get(&from_endpoint).copied().unwrap_or(0);
        if *total_deposits >= WAKE_DEPOSIT_CAP_PER_SESSION
            || caller_count >= WAKE_DEPOSIT_CAP_PER_CALLER
        {
            return;
        }
        let before_len = self.auth.pending_requests().len();
        let was_full = before_len >= REQUEST_INBOX_CAP;
        self.ingest_request(req, dir);
        if self.auth.pending_requests().len() > before_len || was_full {
            *total_deposits += 1;
            *wake_deposits.entry(from_endpoint).or_insert(0) += 1;
        }
        if self.auth.pending_requests().is_empty() {
            self.auth.set_inbox_overflow(false);
        }
    }
}
