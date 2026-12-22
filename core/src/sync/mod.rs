//! Platform-agnostic per-file tree sync: the wire messages + merge state, shared
//! by the browser (`riftpipe-web`) and native (`riftpipe`), so both ends speak ONE
//! protocol over whatever transport (`TreeSync` on iroh or WebRTC).
//!
//! Text files (`*.md`) are eg-walker CRDTs synced as
//! **events**: peers exchange version vectors on connect, then ship only the ops
//! the other lacks (`ops_since` / `encode_delta`) — not the whole history every
//! edit. First-connect and reconnect are the same operation ("send me everything
//! since version X"; a fresh peer is X = empty). Structural (non-text) files are
//! last-writer-wins; the same connect handshake carries their `(path, version)`
//! inventory, so a peer that lacks or is stale on one receives it immediately —
//! no re-touch needed. No I/O, no clock — callers persist the result, and their
//! [`DurablePath`] records, and pass a millisecond `now` for LWW versions.

pub mod antientropy;
pub mod blob;
pub mod board_meta;
pub mod capture;
pub mod checkpoint;
pub mod confirm;
pub mod events;
pub mod filter;
pub mod head;
pub mod mode;
pub mod outqueue;
pub mod pacer;
pub mod progress;
pub mod recovery;
pub mod resync;
pub mod session;
pub mod share_mode;
pub mod status;
pub mod telemetry;
pub mod telemetry_manifest;

mod paths;
mod syncer;
mod tombstone;
mod wal_wire;
mod wire;

#[cfg(test)]
mod tests;

pub(crate) use paths::deletable_path;
pub use blob::{
    blob_auth_sign_bytes, blob_frame_aad, board_secret_stream_key, missing_chunk_indices,
    open_blob_frame, seal_blob_frame, BlobAuthPayload, BlobDenyReason, BlobDirection, BlobError,
    BlobHandshakeReply, BlobHash, BlobManifest, BlobRequest, BlobResponse, BlobStreamOpen,
    PeerCapabilities, RestrictedBlobAuth, BLOB_ALPN, DEFAULT_CHUNK_SIZE,
    DEFAULT_LARGE_FILE_THRESHOLD, LARGE_FILE_TRANSPORT_VERSION, MAX_BLOB_BYTES,
    MAX_CHUNK_REQUEST_BATCH, MAX_CHUNK_SIZE, MAX_HANDSHAKE_REPLY_BYTES, MAX_STREAM_OPEN_BYTES,
    MAX_WIRE_FRAME_BYTES, MIN_CHUNK_SIZE,
};
pub use capture::{
    diff_snapshots, extract_blob_snapshot, extract_kv_toml_snapshot, extract_markdown_snapshot,
    extract_record_snapshot, extract_snapshot, is_excluded_capture_path, parse_context_json,
    BlobSnapshot, CaptureAction, CaptureCoalescer, CaptureConfig, CaptureFormat, CaptureRule,
    CaptureValue, CapturedEvent, MarkdownOptions, MarkdownSnapshot, RecordSnapshot, Snapshot,
    KIND_FILE_CREATE, KIND_FILE_DELETE, KIND_FILE_UPDATE, KIND_RECORD_CREATE, KIND_RECORD_DELETE,
    KIND_RECORD_UPDATE, MAX_FIELDS_PER_EVENT, MAX_FRONTMATTER_BYTES, MAX_HEADING_CHARS,
    MAX_KV_TOML_BYTES, MAX_LIST_ITEMS, MAX_LIST_ITEM_CHARS, MAX_SECTIONS, MAX_SECTION_CHARS,
    MAX_VALUE_CHARS,
};
pub use checkpoint::{CommittedOffset, ConsumerCheckpoint, CHECKPOINT_VERSION};
pub use confirm::{PathConfirm, PeerSyncConfirm, SyncConfirmSnapshot, SyncConfirmTracker};
pub use filter::{
    glob_match, is_internal_path, normalize_rel_path, parse_ignore_file, parse_ignore_rule,
    IgnoreRule, PathFilter, PathFilterConfig, DEFAULT_IGNORE_PATTERNS, IGNORE_FILE_NAME,
    INTERNAL_IGNORE_PREFIX,
};
pub use mode::{
    InboundFilter, OutboundAllowList, PathAllowList, SyncMode, WirePathFilter,
    WIRE_FILTER_MAX_PATH_LEN, WIRE_FILTER_MAX_RULES,
};
pub use paths::{
    fingerprint, is_image_path, is_record_path, is_text_path, is_wal_path, record_name,
    DurableKind, DurablePath, Restored,
};
pub use progress::{InFlightFile, PeerProgress, SyncProgressSnapshot, TransferDirection};
pub use share_mode::{ShareMode, ShareModeError};
pub use syncer::{Applied, Change, HeadStateInput, HeadWalEntry, LocalImage, Syncer, WalObserved};
pub use telemetry_manifest::{
    clamp_telemetry_interval_ms, device_id_short, is_valid_board_fp, parse_collector_invite,
    parse_telemetry_wal_path, telemetry_wal_prefix, CollectorInvite, TelemetryManifest,
    TelemetryManifestError, TelemetryRecord, TelemetrySampler, TelemetryWalPath,
    TELEMETRY_ANOMALY_DEBOUNCE_MS, TELEMETRY_DEFAULT_INTERVAL_MS, TELEMETRY_HEARTBEAT_MS,
    TELEMETRY_MANIFEST_DOMAIN_TAG, TELEMETRY_MANIFEST_FILENAME, TELEMETRY_MANIFEST_VERSION,
    TELEMETRY_MAX_INTERVAL_MS, TELEMETRY_MIN_INTERVAL_MS,
};
pub use tombstone::{
    tree_deletion_id, PastTomb, TreeTombstone, TREE_DELETION_IDS_CAP, TREE_PAST_CAP,
    TREE_SEEN_CAP, TREE_SUPERSEDED_CAP, TREE_VV_CAP,
};
pub use wal_wire::{
    WAL_BATCH_BYTES, WAL_BATCH_FRAMES, WAL_MAX_FRAMES_PER_MSG, WAL_REPLY_MAX_BYTES,
};
pub use wire::{
    encode_mesh_frames, sign_inbox_overflow, verify_inbox_overflow, AuthCompleteAnswers, HelloCmp,
    MeshAssembler, MeshMsg, PeerVersion, SyncMsg, VersionMonitor, AUTH_COMPLETE_ANSWER_MS,
    AUTH_COMPLETE_REQUEST_MS, MESH_CHUNK_PAYLOAD, PROTOCOL_VERSION, VERSION_GRACE_MS,
};
