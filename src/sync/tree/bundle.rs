use std::collections::HashMap;
use std::path::Path;

use riftpipe_core::security::epoch::EpochAnnounce;
use riftpipe_core::security::identity::TrustEntry;
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::valid_text_path;
use riftpipe_core::sync::{is_text_path, is_wal_path, Change, DurableKind, DurablePath};

use crate::sync::control::is_canonical_name;
use crate::sync::recovery;

use super::auth::{PendingRequest, REQUEST_INBOX_CAP};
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
        let ts_fallback = now_ms();
        let pending_requests = self
            .requests
            .iter()
            .map(|p| {
                let ts = self
                    .request_received_ms
                    .get(&p.request.device_id)
                    .copied()
                    .unwrap_or(ts_fallback);
                (p.request.clone(), ts)
            })
            .collect();
        BundleSnapshot {
            claimed: self.claimed_hint || self.trust.founder().is_some(),
            auth_caught_up: self.server_auth_caught_up,
            inbox_overflow: self.inbox_overflow && !self.requests.is_empty(),
            durable_paths: self.syncer.all_durable(),
            files: self.syncer.materialize_files(),
            trust: self.trust_entries.clone(),
            epochs: self.epoch_announces().to_vec(),
            pending_requests,
        }
    }

    /// Restore `Syncer`, `TrustLog`, `EpochBook`, `requests`, and `inbox_overflow` from a
    /// validated `BoardBundleV1`.
    pub fn restore_bundle_state(&mut self, bundle: &crate::server::bundle::BoardBundleV1) {
        self.claimed_hint = bundle.claimed;
        self.server_auth_caught_up = bundle.auth_caught_up;
        for entry in &bundle.trust {
            self.add_trust(entry.clone());
        }
        if let Some(book) = self.epochs.as_mut() {
            for announce in &bundle.epochs {
                let _ = book.ingest(announce.clone(), &self.trust);
            }
            let _ = book.retry_pending(&self.trust);
        }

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
                self.syncer.restore(rec.clone(), file, ts_now);
            }
        }
        for (path, bytes) in &bundle.files {
            if is_wal_path(path) {
                self.syncer.wal_observe(path, &String::from_utf8_lossy(bytes));
            }
        }

        self.requests.clear();
        self.request_received_ms.clear();
        let me = self.device_id();
        for (req, ts) in &bundle.pending_requests {
            if !is_canonical_name(&req.name) || !req.verify() {
                continue;
            }
            if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == me {
                continue;
            }
            if let Some(book) = self.epochs.as_mut() {
                let _ = book.learn_request(req);
            }
            if self.requests.iter().any(|r| r.request.device_id == req.device_id) {
                continue;
            }
            if self.requests.len() >= REQUEST_INBOX_CAP {
                self.inbox_overflow = true;
                break;
            }
            self.request_received_ms.insert(req.device_id, *ts);
            self.requests.push(PendingRequest {
                safety: req.safety_code(),
                request: req.clone(),
            });
        }
        self.inbox_overflow = if self.requests.is_empty() {
            false
        } else {
            self.inbox_overflow || bundle.inbox_overflow
        };
        self.last_mode = self.mode();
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
                        if let Some(parent) = full.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&full, &bytes)?;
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
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, &bytes)?;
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
        if self.epochs.is_none() || !is_canonical_name(&req.name) || !req.verify() {
            return;
        }
        // Authorized peers (or self) never consume an unapproved join-request deposit slot,
        // though we still let `ingest_request` teach the epoch book their wrap key.
        if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            self.ingest_request(req, dir);
            return;
        }
        if self.requests.iter().any(|r| r.request.device_id == req.device_id) {
            self.ingest_request(req, dir);
            return;
        }
        let caller_count = wake_deposits.get(&from_endpoint).copied().unwrap_or(0);
        if *total_deposits >= WAKE_DEPOSIT_CAP_PER_SESSION
            || caller_count >= WAKE_DEPOSIT_CAP_PER_CALLER
        {
            return;
        }
        let before_len = self.requests.len();
        let was_full = before_len >= REQUEST_INBOX_CAP;
        self.ingest_request(req, dir);
        if self.requests.len() > before_len || was_full {
            *total_deposits += 1;
            *wake_deposits.entry(from_endpoint).or_insert(0) += 1;
        }
        if self.requests.is_empty() {
            self.inbox_overflow = false;
        }
    }
}
