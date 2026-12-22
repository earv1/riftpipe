//! Authenticated content-addressed chunked blob streaming over `BLOB_ALPN`
//! (`b"riftpipe/blob/1"`).
//!
//! - [`BlobRouter`] implements [`iroh::protocol::ProtocolHandler`] on a shared
//!   [`crate::sync::MeshNode`] (or standalone [`crate::sync::mesh::MeshConn`]),
//!   dispatching incoming streams strictly by `topic` to per-board [`BoardBlobContext`]s.
//! - In Restricted mode, every stream requires an Ed25519 signature by an active,
//!   non-revoked `TrustLog` device binding both QUIC `EndpointId`s, `board_binding`,
//!   `epoch_gen`, and `stream_nonce`, encrypts all post-handshake frames with the active
//!   `EpochKey`, and re-checks membership + active epoch before every chunk batch.
//! - [`fetch_blob`] / [`fetch_blob_from_peer`] pipeline chunk requests in bounded batches
//!   (`FETCH_BATCH_CHUNKS = 8`), verifying every chunk's BLAKE3 hash before writing to
//!   resumable staging.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointId};
use riftpipe_core::security::crypto::{BoardSecret, MeshCipher};
use riftpipe_core::security::identity::{verify as verify_device_sig, BoardBinding, DeviceId, DeviceKey};
use riftpipe_core::sync::blob::{
    blob_auth_sign_bytes, blob_frame_aad, board_secret_stream_key, open_blob_frame,
    seal_blob_frame, BlobAuthPayload, BlobDenyReason, BlobDirection, BlobError,
    BlobHandshakeReply, BlobHash, BlobManifest, BlobRequest, BlobResponse, BlobStreamOpen,
    RestrictedBlobAuth, BLOB_ALPN, LARGE_FILE_TRANSPORT_VERSION, MAX_CHUNK_REQUEST_BATCH,
    MAX_HANDSHAKE_REPLY_BYTES, MAX_STREAM_OPEN_BYTES, MAX_WIRE_FRAME_BYTES,
};
use riftpipe_core::sync::progress::TransferDirection;
use tokio::sync::{mpsc, Semaphore};

use crate::sync::blob_store::{read_verified_chunk, BlobStaging, BlobStoreError};

/// Max concurrent disk chunk reads across a `BlobRouter` (8 * 512 KiB = <= 4 MiB RAM).
pub const MAX_CONCURRENT_CHUNK_READS: usize = 8;
/// Number of chunk indices requested per pipelined `GetChunks` batch.
pub const FETCH_BATCH_CHUNKS: usize = 8;
/// Max concurrent background blob downloads per mesh session.
pub const MAX_CONCURRENT_BLOB_FETCHES: usize = 2;

/// Atomic counters for blob transport traffic and security decisions.
#[derive(Debug, Default)]
pub struct BlobTransferCounters {
    pub bytes_sent: AtomicU64,
    pub bytes_recv: AtomicU64,
    pub chunks_sent: AtomicU64,
    pub chunks_recv: AtomicU64,
    pub chunks_reused_local: AtomicU64,
    pub streams_accepted: AtomicU64,
    pub streams_denied: AtomicU64,
}

/// Snapshot of [`BlobTransferCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlobTransferStats {
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub chunks_sent: u64,
    pub chunks_recv: u64,
    pub chunks_reused_local: u64,
    pub streams_accepted: u64,
    pub streams_denied: u64,
}

impl BlobTransferCounters {
    pub fn snapshot(&self) -> BlobTransferStats {
        BlobTransferStats {
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_recv: self.bytes_recv.load(Ordering::Relaxed),
            chunks_sent: self.chunks_sent.load(Ordering::Relaxed),
            chunks_recv: self.chunks_recv.load(Ordering::Relaxed),
            chunks_reused_local: self.chunks_reused_local.load(Ordering::Relaxed),
            streams_accepted: self.streams_accepted.load(Ordering::Relaxed),
            streams_denied: self.streams_denied.load(Ordering::Relaxed),
        }
    }
}

/// Immutable point-in-time snapshot of a single board's auth state and live servable blobs.
pub struct BoardAuthSnapshot {
    pub board_secret: BoardSecret,
    pub board_binding: BoardBinding,
    pub cipher: MeshCipher,
    /// `true` when `AccessMode::Restricted` OR `EpochBook` has an active epoch.
    pub is_restricted: bool,
    /// Active, non-revoked members with read capability (`role.can_read()`:
    /// Admin, Member, Viewer — explicitly excluding `Role::Drop`).
    pub readable_devices: HashSet<DeviceId>,
    /// Latest known epoch generation sequence (`EpochBook::latest_known_seq()`).
    pub active_epoch_gen: Option<u64>,
    /// Held symmetric key for `active_epoch_gen`, if this peer holds it.
    pub active_epoch_key: Option<[u8; 32]>,
    /// ONLY currently live active `BlobManifest`s on this board (paths already resolved
    /// strictly inside `content_root`).
    pub active_blobs: HashMap<BlobHash, (PathBuf, BlobManifest)>,
}

impl fmt::Debug for BoardAuthSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoardAuthSnapshot")
            .field("topic", &self.board_binding.topic)
            .field("is_restricted", &self.is_restricted)
            .field("readable_devices", &self.readable_devices.len())
            .field("active_epoch_gen", &self.active_epoch_gen)
            .field("has_active_epoch_key", &self.active_epoch_key.is_some())
            .field("active_blobs", &self.active_blobs.len())
            .finish()
    }
}

impl BoardAuthSnapshot {
    /// Whether `device_id` is currently authorized to read this board.
    pub fn can_read(&self, device_id: &DeviceId) -> bool {
        self.readable_devices.contains(device_id)
    }

    /// Return the symmetric key for `epoch_gen` iff it matches the active epoch generation.
    /// Rejects stale pre-revocation epochs.
    pub fn active_epoch_key_for(&self, epoch_gen: u64) -> Option<[u8; 32]> {
        if self.active_epoch_gen == Some(epoch_gen) {
            self.active_epoch_key
        } else {
            None
        }
    }
}

/// Live chunk-level transfer progress event emitted by [`BlobRouter`] (serving)
/// and [`fetch_blob_staged_with_progress`] (fetching).
#[derive(Debug, Clone)]
pub struct BlobProgressEvent {
    pub peer_id: [u8; 32],
    pub file_hash: BlobHash,
    pub path: Option<String>,
    pub direction: TransferDirection,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub chunks_done: u32,
    pub chunks_total: u32,
    pub finished: bool,
}

/// Live per-board authorization & active-blob context registered with a [`BlobRouter`].
#[derive(Debug)]
pub struct BoardBlobContext {
    snapshot: RwLock<Arc<BoardAuthSnapshot>>,
    progress_tx: RwLock<Option<mpsc::UnboundedSender<BlobProgressEvent>>>,
}

impl BoardBlobContext {
    pub fn new(initial: BoardAuthSnapshot) -> Self {
        Self {
            snapshot: RwLock::new(Arc::new(initial)),
            progress_tx: RwLock::new(None),
        }
    }

    pub fn update(&self, next: BoardAuthSnapshot) {
        *self.snapshot.write().unwrap() = Arc::new(next);
    }

    pub fn snapshot(&self) -> Arc<BoardAuthSnapshot> {
        Arc::clone(&self.snapshot.read().unwrap())
    }

    pub fn set_progress_tx(&self, tx: Option<mpsc::UnboundedSender<BlobProgressEvent>>) {
        *self.progress_tx.write().unwrap() = tx;
    }

    pub(crate) fn emit_progress(&self, event: BlobProgressEvent) {
        if let Some(tx) = self.progress_tx.read().unwrap().as_ref() {
            let _ = tx.send(event);
        }
    }
}

/// Shared `BLOB_ALPN` protocol handler multiplexing any number of boards on one
/// `iroh::Endpoint` with strict cross-board isolation.
#[derive(Clone)]
pub struct BlobRouter {
    local_endpoint_id: [u8; 32],
    boards: Arc<RwLock<HashMap<[u8; 32], Arc<BoardBlobContext>>>>,
    read_sem: Arc<Semaphore>,
    counters: Arc<BlobTransferCounters>,
}

impl fmt::Debug for BlobRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.boards.read().map(|b| b.len()).unwrap_or(0);
        f.debug_struct("BlobRouter")
            .field("boards", &count)
            .field("counters", &self.counters.snapshot())
            .finish()
    }
}

impl BlobRouter {
    pub fn new(local_endpoint_id: EndpointId) -> Self {
        Self {
            local_endpoint_id: *local_endpoint_id.as_bytes(),
            boards: Arc::new(RwLock::new(HashMap::new())),
            read_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_CHUNK_READS)),
            counters: Arc::new(BlobTransferCounters::default()),
        }
    }

    pub fn register_board(&self, topic: [u8; 32], ctx: Arc<BoardBlobContext>) {
        self.boards.write().unwrap().insert(topic, ctx);
    }

    pub fn unregister_board(&self, topic: &[u8; 32]) {
        self.boards.write().unwrap().remove(topic);
    }

    pub fn counters(&self) -> &Arc<BlobTransferCounters> {
        &self.counters
    }

    fn lookup_board(&self, topic: &[u8; 32]) -> Option<Arc<BoardBlobContext>> {
        self.boards.read().unwrap().get(topic).cloned()
    }
}

impl ProtocolHandler for BlobRouter {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_id = *connection.remote_id().as_bytes();
        loop {
            let (send, recv) = match connection.accept_bi().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let router = self.clone();
            tokio::spawn(async move {
                let _ = router.handle_stream(remote_id, send, recv).await;
            });
        }
        Ok(())
    }
}

impl BlobRouter {
    async fn handle_stream(
        &self,
        remote_id: [u8; 32],
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<(), String> {
        // 1. Read cleartext `BlobStreamOpen` (capped at 64 KiB).
        let open_bytes = match read_len_prefixed(&mut recv, MAX_STREAM_OPEN_BYTES).await {
            Ok(Some(b)) => b,
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        };
        let open: BlobStreamOpen = match postcard::from_bytes(&open_bytes) {
            Ok(o) => o,
            Err(_) => {
                self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                let _ = write_handshake_reply(
                    &mut send,
                    &BlobHandshakeReply::Denied {
                        reason: BlobDenyReason::InvalidRequest,
                    },
                )
                .await;
                let _ = send.finish();
                return Ok(());
            }
        };

        // 2. Dispatch strictly by `topic`.
        let Some(ctx) = self.lookup_board(&open.topic) else {
            self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
            let _ = write_handshake_reply(
                &mut send,
                &BlobHandshakeReply::Denied {
                    reason: BlobDenyReason::UnknownBoard,
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        };

        let snap = ctx.snapshot();

        // 3. Authenticate `BoardSecret` by opening `sealed_auth` with AAD = topic.
        let Some(auth_plain) = snap.cipher.open_aad(&open.sealed_auth, &open.topic) else {
            self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
            let _ = write_handshake_reply(
                &mut send,
                &BlobHandshakeReply::Denied {
                    reason: BlobDenyReason::Unauthorized,
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        };

        let payload: BlobAuthPayload = match postcard::from_bytes(&auth_plain) {
            Ok(p) => p,
            Err(_) => {
                self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                let _ = write_handshake_reply(
                    &mut send,
                    &BlobHandshakeReply::Denied {
                        reason: BlobDenyReason::InvalidRequest,
                    },
                )
                .await;
                let _ = send.finish();
                return Ok(());
            }
        };

        if payload.transport_version != LARGE_FILE_TRANSPORT_VERSION {
            self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
            let _ = write_handshake_reply(
                &mut send,
                &BlobHandshakeReply::Denied {
                    reason: BlobDenyReason::InvalidRequest,
                },
            )
            .await;
            let _ = send.finish();
            return Ok(());
        }

        // 4. Enforce Restricted-mode membership, Ed25519 signature, and active EpochBook key.
        let (stream_key, restricted_auth_check): ([u8; 32], Option<(DeviceId, u64)>) =
            if snap.is_restricted {
                let Some(auth) = payload.restricted_auth else {
                    self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                    let _ = write_handshake_reply(
                        &mut send,
                        &BlobHandshakeReply::Denied {
                            reason: BlobDenyReason::Unauthorized,
                        },
                    )
                    .await;
                    let _ = send.finish();
                    return Ok(());
                };
                if !snap.can_read(&auth.device_id) {
                    self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                    let _ = write_handshake_reply(
                        &mut send,
                        &BlobHandshakeReply::Denied {
                            reason: BlobDenyReason::Unauthorized,
                        },
                    )
                    .await;
                    let _ = send.finish();
                    return Ok(());
                }
                let sign_bytes = blob_auth_sign_bytes(
                    &snap.board_binding.topic,
                    &remote_id,
                    &self.local_endpoint_id,
                    auth.epoch_gen,
                    &payload.stream_nonce,
                );
                if !verify_device_sig(&auth.device_id, &sign_bytes, &auth.sig) {
                    self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                    let _ = write_handshake_reply(
                        &mut send,
                        &BlobHandshakeReply::Denied {
                            reason: BlobDenyReason::Unauthorized,
                        },
                    )
                    .await;
                    let _ = send.finish();
                    return Ok(());
                }
                let Some(epoch_key) = snap.active_epoch_key_for(auth.epoch_gen) else {
                    self.counters.streams_denied.fetch_add(1, Ordering::Relaxed);
                    let _ = write_handshake_reply(
                        &mut send,
                        &BlobHandshakeReply::Denied {
                            reason: BlobDenyReason::EpochMismatch,
                        },
                    )
                    .await;
                    let _ = send.finish();
                    return Ok(());
                };
                (epoch_key, Some((auth.device_id, auth.epoch_gen)))
            } else {
                (board_secret_stream_key(&snap.board_secret), None)
            };

        self.counters
            .streams_accepted
            .fetch_add(1, Ordering::Relaxed);
        write_handshake_reply(
            &mut send,
            &BlobHandshakeReply::Ready {
                transport_version: LARGE_FILE_TRANSPORT_VERSION,
                active_epoch: snap.active_epoch_gen,
            },
        )
        .await?;

        // 5. Post-handshake AEAD request/response loop.
        let board_binding = snap.board_binding.topic;
        let stream_nonce = payload.stream_nonce;
        let mut c2s_seq: u64 = 0;
        let mut s2c_seq: u64 = 0;

        struct ServeProgressGuard {
            ctx: Arc<BoardBlobContext>,
            peer_id: [u8; 32],
            active: HashMap<BlobHash, (u32, u64, u64, u32)>,
        }
        impl Drop for ServeProgressGuard {
            fn drop(&mut self) {
                for (file_hash, (chunks_done, transferred_bytes, total_bytes, chunks_total)) in
                    self.active.drain()
                {
                    self.ctx.emit_progress(BlobProgressEvent {
                        peer_id: self.peer_id,
                        file_hash,
                        path: None,
                        direction: TransferDirection::Sending,
                        total_bytes,
                        transferred_bytes,
                        chunks_done,
                        chunks_total,
                        finished: true,
                    });
                }
            }
        }
        let mut serve_guard = ServeProgressGuard {
            ctx: Arc::clone(&ctx),
            peer_id: remote_id,
            active: HashMap::new(),
        };

        while let Some(ct) = read_len_prefixed(&mut recv, MAX_WIRE_FRAME_BYTES + 64).await? {
            let aad = blob_frame_aad(
                &board_binding,
                &stream_nonce,
                BlobDirection::ClientToServer,
                c2s_seq,
            );
            let plain = match open_blob_frame(
                &stream_key,
                &stream_nonce,
                BlobDirection::ClientToServer,
                c2s_seq,
                &aad,
                &ct,
            ) {
                Ok(p) => p,
                Err(_) => break,
            };
            c2s_seq = c2s_seq.saturating_add(1);

            let req: BlobRequest = match postcard::from_bytes(&plain) {
                Ok(r) => r,
                Err(_) => break,
            };

            match req {
                BlobRequest::Close => {
                    let _ = send_sealed_response(
                        &mut send,
                        &stream_key,
                        &board_binding,
                        &stream_nonce,
                        &mut s2c_seq,
                        &BlobResponse::Done,
                    )
                    .await;
                    break;
                }
                BlobRequest::GetChunks { file_hash, indices } => {
                    if indices.len() > MAX_CHUNK_REQUEST_BATCH {
                        let _ = send_sealed_response(
                            &mut send,
                            &stream_key,
                            &board_binding,
                            &stream_nonce,
                            &mut s2c_seq,
                            &BlobResponse::Denied {
                                reason: BlobDenyReason::InvalidRequest,
                            },
                        )
                        .await;
                        break;
                    }

                    // Mid-stream revocation & epoch rotation check on EVERY batch!
                    let live = ctx.snapshot();
                    if live.is_restricted {
                        match restricted_auth_check {
                            None => {
                                let _ = send_sealed_response(
                                    &mut send,
                                    &stream_key,
                                    &board_binding,
                                    &stream_nonce,
                                    &mut s2c_seq,
                                    &BlobResponse::Denied {
                                        reason: BlobDenyReason::Unauthorized,
                                    },
                                )
                                .await;
                                break;
                            }
                            Some((dev_id, epoch_gen)) => {
                                if !live.can_read(&dev_id) {
                                    let _ = send_sealed_response(
                                        &mut send,
                                        &stream_key,
                                        &board_binding,
                                        &stream_nonce,
                                        &mut s2c_seq,
                                        &BlobResponse::Denied {
                                            reason: BlobDenyReason::Unauthorized,
                                        },
                                    )
                                    .await;
                                    break;
                                }
                                if live.active_epoch_gen != Some(epoch_gen) {
                                    let _ = send_sealed_response(
                                        &mut send,
                                        &stream_key,
                                        &board_binding,
                                        &stream_nonce,
                                        &mut s2c_seq,
                                        &BlobResponse::Denied {
                                            reason: BlobDenyReason::EpochMismatch,
                                        },
                                    )
                                    .await;
                                    break;
                                }
                            }
                        }
                    }

                    // Live-manifest authorization: ONLY serve currently active manifests on THIS board.
                    let Some((path, manifest)) = live.active_blobs.get(&file_hash).cloned() else {
                        send_sealed_response(
                            &mut send,
                            &stream_key,
                            &board_binding,
                            &stream_nonce,
                            &mut s2c_seq,
                            &BlobResponse::Denied {
                                reason: BlobDenyReason::NotFound,
                            },
                        )
                        .await?;
                        continue;
                    };

                    for idx in indices {
                        let permit = self
                            .read_sem
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|e| e.to_string())?;
                        let path_c = path.clone();
                        let manifest_c = manifest.clone();
                        let chunk_res = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            read_verified_chunk(&path_c, &manifest_c, idx)
                        })
                        .await
                        .map_err(|e| e.to_string())?;

                        match chunk_res {
                            Ok(data) => {
                                let n = data.len() as u64;
                                send_sealed_response(
                                    &mut send,
                                    &stream_key,
                                    &board_binding,
                                    &stream_nonce,
                                    &mut s2c_seq,
                                    &BlobResponse::Chunk {
                                        file_hash,
                                        index: idx,
                                        data,
                                    },
                                )
                                .await?;
                                self.counters.chunks_sent.fetch_add(1, Ordering::Relaxed);
                                self.counters.bytes_sent.fetch_add(n, Ordering::Relaxed);
                                let chunks_total = manifest.chunk_count() as u32;
                                let total_bytes = manifest.total_len;
                                let entry = serve_guard
                                    .active
                                    .entry(file_hash)
                                    .or_insert((0, 0, total_bytes, chunks_total));
                                entry.0 = entry.0.saturating_add(1).min(chunks_total);
                                entry.1 = entry.1.saturating_add(n).min(total_bytes);
                                let (chunks_done, transferred_bytes) = (entry.0, entry.1);
                                let finished = chunks_done >= chunks_total;
                                if finished {
                                    serve_guard.active.remove(&file_hash);
                                }
                                ctx.emit_progress(BlobProgressEvent {
                                    peer_id: remote_id,
                                    file_hash,
                                    path: None,
                                    direction: TransferDirection::Sending,
                                    total_bytes,
                                    transferred_bytes,
                                    chunks_done,
                                    chunks_total,
                                    finished,
                                });
                            }
                            Err(BlobStoreError::Missing) | Err(BlobStoreError::Io(_)) => {
                                send_sealed_response(
                                    &mut send,
                                    &stream_key,
                                    &board_binding,
                                    &stream_nonce,
                                    &mut s2c_seq,
                                    &BlobResponse::Missing {
                                        file_hash,
                                        index: idx,
                                    },
                                )
                                .await?;
                            }
                        }
                    }

                    send_sealed_response(
                        &mut send,
                        &stream_key,
                        &board_binding,
                        &stream_nonce,
                        &mut s2c_seq,
                        &BlobResponse::Done,
                    )
                    .await?;
                }
            }
        }

        let _ = send.finish();
        Ok(())
    }
}

/// Client-side auth material for dialing a peer over `BLOB_ALPN`.
pub struct BlobFetchAuth {
    pub board_secret: BoardSecret,
    pub board_binding: BoardBinding,
    pub cipher: MeshCipher,
    pub is_restricted: bool,
    /// Required when `is_restricted == true`.
    pub device_key: Option<DeviceKey>,
    /// Required when `is_restricted == true`.
    pub active_epoch_gen: Option<u64>,
    /// Required when `is_restricted == true`.
    pub active_epoch_key: Option<[u8; 32]>,
}

impl BlobFetchAuth {
    pub fn clone_auth(&self) -> Self {
        Self {
            board_secret: self.board_secret,
            board_binding: self.board_binding,
            cipher: self.board_secret.mesh_cipher(),
            is_restricted: self.is_restricted,
            device_key: self.device_key.as_ref().map(|k| DeviceKey::from_seed(&k.seed())),
            active_epoch_gen: self.active_epoch_gen,
            active_epoch_key: self.active_epoch_key,
        }
    }
}

/// Summary of a completed blob fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchSummary {
    pub chunks_fetched: usize,
    pub chunks_reused_local: usize,
    pub bytes_fetched: u64,
}

/// Errors returned by [`fetch_blob`] / [`fetch_blob_from_peer`].
#[derive(Debug)]
pub enum BlobFetchError {
    Denied(BlobDenyReason),
    Verify(BlobError),
    MissingChunk(u32),
    NoCandidates,
    AuthUnavailable(&'static str),
    Transport(String),
    Io(io::Error),
}

impl fmt::Display for BlobFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(r) => write!(f, "blob request denied: {r:?}"),
            Self::Verify(e) => write!(f, "blob verification error: {e}"),
            Self::MissingChunk(i) => write!(f, "peer missing blob chunk {i}"),
            Self::NoCandidates => write!(f, "no candidate peers available for blob fetch"),
            Self::AuthUnavailable(m) => write!(f, "blob auth unavailable: {m}"),
            Self::Transport(s) => write!(f, "blob transport error: {s}"),
            Self::Io(e) => write!(f, "blob I/O error: {e}"),
        }
    }
}

impl std::error::Error for BlobFetchError {}

/// Open a `BLOB_ALPN` stream to `peer_id`, run the authenticated handshake, and request
/// `indices` for `file_hash` (used both by [`fetch_blob_from_peer`] and security tests).
pub async fn probe_blob_request(
    endpoint: &Endpoint,
    peer_id: EndpointId,
    auth: &BlobFetchAuth,
    file_hash: BlobHash,
    indices: Vec<u32>,
) -> Result<Vec<BlobResponse>, BlobFetchError> {
    let conn = endpoint
        .connect(peer_id, BLOB_ALPN)
        .await
        .map_err(|e| BlobFetchError::Transport(e.to_string()))?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| BlobFetchError::Transport(e.to_string()))?;

    let (stream_key, stream_nonce, board_binding) =
        client_handshake(endpoint.id(), peer_id, auth, &mut send, &mut recv).await?;

    let mut c2s_seq: u64 = 0;
    let mut s2c_seq: u64 = 0;
    send_sealed_request(
        &mut send,
        &stream_key,
        &board_binding,
        &stream_nonce,
        &mut c2s_seq,
        &BlobRequest::GetChunks { file_hash, indices },
    )
    .await
    .map_err(BlobFetchError::Transport)?;

    let mut out = Vec::new();
    loop {
        let resp = recv_sealed_response(
            &mut recv,
            &stream_key,
            &board_binding,
            &stream_nonce,
            &mut s2c_seq,
        )
        .await?;
        let done = matches!(resp, BlobResponse::Done | BlobResponse::Denied { .. });
        out.push(resp);
        if done {
            break;
        }
    }
    let _ = send_sealed_request(
        &mut send,
        &stream_key,
        &board_binding,
        &stream_nonce,
        &mut c2s_seq,
        &BlobRequest::Close,
    )
    .await;
    let _ = send.finish();
    Ok(out)
}

/// Fetch all remaining missing chunks of `staging` from `peer_id` over `BLOB_ALPN`, verifying
/// every chunk before writing to `.part`.
pub async fn fetch_blob_from_peer(
    endpoint: &Endpoint,
    peer_id: EndpointId,
    auth: &BlobFetchAuth,
    staging: &mut BlobStaging,
    counters: Option<&BlobTransferCounters>,
) -> Result<(usize, u64), BlobFetchError> {
    fetch_blob_from_peer_with_progress(endpoint, peer_id, auth, staging, counters, None, None).await
}

/// Same as [`fetch_blob_from_peer`], emitting live chunk-level [`BlobProgressEvent`]s to
/// `progress_tx` when provided.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_blob_from_peer_with_progress(
    endpoint: &Endpoint,
    peer_id: EndpointId,
    auth: &BlobFetchAuth,
    staging: &mut BlobStaging,
    counters: Option<&BlobTransferCounters>,
    path: Option<&str>,
    progress_tx: Option<&mpsc::UnboundedSender<BlobProgressEvent>>,
) -> Result<(usize, u64), BlobFetchError> {
    let missing = staging.missing_indices();
    if missing.is_empty() {
        return Ok((0, 0));
    }

    let conn = endpoint
        .connect(peer_id, BLOB_ALPN)
        .await
        .map_err(|e| BlobFetchError::Transport(e.to_string()))?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| BlobFetchError::Transport(e.to_string()))?;

    let (stream_key, stream_nonce, board_binding) =
        client_handshake(endpoint.id(), peer_id, auth, &mut send, &mut recv).await?;

    let file_hash = staging.manifest().file_hash;
    let mut c2s_seq: u64 = 0;
    let mut s2c_seq: u64 = 0;
    let mut chunks_fetched = 0usize;
    let mut bytes_fetched = 0u64;

    for batch in missing.chunks(FETCH_BATCH_CHUNKS) {
        send_sealed_request(
            &mut send,
            &stream_key,
            &board_binding,
            &stream_nonce,
            &mut c2s_seq,
            &BlobRequest::GetChunks {
                file_hash,
                indices: batch.to_vec(),
            },
        )
        .await
        .map_err(BlobFetchError::Transport)?;

        let mut expected_set: HashSet<u32> = batch.iter().copied().collect();
        loop {
            let resp = recv_sealed_response(
                &mut recv,
                &stream_key,
                &board_binding,
                &stream_nonce,
                &mut s2c_seq,
            )
            .await?;
            match resp {
                BlobResponse::Chunk {
                    file_hash: fh,
                    index,
                    data,
                } => {
                    if fh != file_hash || !expected_set.remove(&index) {
                        return Err(BlobFetchError::Verify(BlobError::WireDecode));
                    }
                    let n = data.len() as u64;
                    staging
                        .write_verified_chunk(index, &data)
                        .map_err(BlobFetchError::Verify)?;
                    chunks_fetched += 1;
                    bytes_fetched += n;
                    if let Some(c) = counters {
                        c.chunks_recv.fetch_add(1, Ordering::Relaxed);
                        c.bytes_recv.fetch_add(n, Ordering::Relaxed);
                    }
                    if let Some(tx) = progress_tx {
                        let m = staging.manifest();
                        let chunks_done = staging.have_count() as u32;
                        let chunks_total = m.chunk_count() as u32;
                        let transferred_bytes = if staging.is_complete() {
                            m.total_len
                        } else {
                            (chunks_done as u64)
                                .saturating_mul(m.chunk_size as u64)
                                .min(m.total_len)
                        };
                        let _ = tx.send(BlobProgressEvent {
                            peer_id: *peer_id.as_bytes(),
                            file_hash,
                            path: path.map(ToString::to_string),
                            direction: TransferDirection::Receiving,
                            total_bytes: m.total_len,
                            transferred_bytes,
                            chunks_done,
                            chunks_total,
                            finished: staging.is_complete(),
                        });
                    }
                }
                BlobResponse::Missing { index, .. } => {
                    return Err(BlobFetchError::MissingChunk(index));
                }
                BlobResponse::Denied { reason } => {
                    return Err(BlobFetchError::Denied(reason));
                }
                BlobResponse::Done => break,
                BlobResponse::Ready { .. } => {}
            }
        }
        staging.flush_meta().map_err(BlobFetchError::Io)?;
        if !expected_set.is_empty() {
            let first = *expected_set.iter().next().unwrap();
            return Err(BlobFetchError::MissingChunk(first));
        }
    }

    let _ = send_sealed_request(
        &mut send,
        &stream_key,
        &board_binding,
        &stream_nonce,
        &mut c2s_seq,
        &BlobRequest::Close,
    )
    .await;
    let _ = send.finish();
    Ok((chunks_fetched, bytes_fetched))
}

/// High-level resumable + deduplicated blob fetch into `<state_dir>/blob-staging/`.
///
/// 1. Opens `<state_dir>/blob-staging/<hash>.{part,meta}` (resuming any verified chunks).
/// 2. Seeds matching chunks from `seed_target` (read-only) and `local_blobs` (O(chunk) RAM).
/// 3. Fetches only remaining missing chunks across `candidates`, failing over on error or
///    tampered chunks.
/// 4. Verifies the full-file BLAKE3 hash inside staging and returns `(BlobStaging, FetchSummary)`
///    WITHOUT touching `seed_target` on disk, so the caller can re-check liveness before commit.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_blob_staged(
    endpoint: &Endpoint,
    candidates: &[EndpointId],
    auth: &BlobFetchAuth,
    state_dir: &Path,
    seed_target: Option<&Path>,
    manifest: &BlobManifest,
    local_blobs: &[(PathBuf, BlobManifest)],
    counters: Option<&BlobTransferCounters>,
) -> Result<(BlobStaging, FetchSummary), BlobFetchError> {
    fetch_blob_staged_with_progress(
        endpoint,
        candidates,
        auth,
        state_dir,
        seed_target,
        manifest,
        local_blobs,
        counters,
        None,
        None,
    )
    .await
}

/// Same as [`fetch_blob_staged`], emitting live chunk-level [`BlobProgressEvent`]s to
/// `progress_tx` when provided.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_blob_staged_with_progress(
    endpoint: &Endpoint,
    candidates: &[EndpointId],
    auth: &BlobFetchAuth,
    state_dir: &Path,
    seed_target: Option<&Path>,
    manifest: &BlobManifest,
    local_blobs: &[(PathBuf, BlobManifest)],
    counters: Option<&BlobTransferCounters>,
    path: Option<&str>,
    progress_tx: Option<&mpsc::UnboundedSender<BlobProgressEvent>>,
) -> Result<(BlobStaging, FetchSummary), BlobFetchError> {
    let mut staging = BlobStaging::open(state_dir, manifest).map_err(BlobFetchError::Io)?;

    let mut chunks_reused_local = seed_target
        .map(|p| staging.seed_from_existing_file(p))
        .unwrap_or(0);
    chunks_reused_local += staging.seed_from_local_blobs(local_blobs);
    if chunks_reused_local > 0 {
        if let Some(c) = counters {
            c.chunks_reused_local
                .fetch_add(chunks_reused_local as u64, Ordering::Relaxed);
        }
    }

    let mut total_fetched = 0usize;
    let mut total_bytes = 0u64;

    if !staging.is_complete() {
        if candidates.is_empty() {
            return Err(BlobFetchError::NoCandidates);
        }
        let mut last_err: Option<BlobFetchError> = None;
        for &peer_id in candidates {
            if staging.is_complete() {
                break;
            }
            match fetch_blob_from_peer_with_progress(
                endpoint,
                peer_id,
                auth,
                &mut staging,
                counters,
                path,
                progress_tx,
            )
            .await
            {
                Ok((c, b)) => {
                    total_fetched += c;
                    total_bytes += b;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        if !staging.is_complete() {
            return Err(last_err.unwrap_or(BlobFetchError::NoCandidates));
        }
    }

    staging.verify_full_hash().map_err(BlobFetchError::Verify)?;
    Ok((
        staging,
        FetchSummary {
            chunks_fetched: total_fetched,
            chunks_reused_local,
            bytes_fetched: total_bytes,
        },
    ))
}

/// High-level resumable + deduplicated blob fetch across ordered `candidates`,
/// verifying full-file BLAKE3 and atomically committing to `target_path`.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_blob(
    endpoint: &Endpoint,
    candidates: &[EndpointId],
    auth: &BlobFetchAuth,
    state_dir: &Path,
    target_path: &Path,
    manifest: &BlobManifest,
    local_blobs: &[(PathBuf, BlobManifest)],
    counters: Option<&BlobTransferCounters>,
) -> Result<FetchSummary, BlobFetchError> {
    let (staging, summary) = fetch_blob_staged(
        endpoint,
        candidates,
        auth,
        state_dir,
        Some(target_path),
        manifest,
        local_blobs,
        counters,
    )
    .await?;
    staging.commit_to(target_path).map_err(BlobFetchError::Io)?;
    Ok(summary)
}

async fn client_handshake(
    local_endpoint_id: EndpointId,
    remote_endpoint_id: EndpointId,
    auth: &BlobFetchAuth,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<([u8; 32], [u8; 24], [u8; 32]), BlobFetchError> {
    let stream_nonce: [u8; 24] = rand::random();

    let topic = auth.board_secret.topic();
    let board_binding = auth.board_binding.topic;

    let (restricted_auth, stream_key) = if auth.is_restricted {
        let dev_key = auth
            .device_key
            .as_ref()
            .ok_or(BlobFetchError::AuthUnavailable("missing device key"))?;
        let epoch_gen = auth
            .active_epoch_gen
            .ok_or(BlobFetchError::AuthUnavailable("missing active epoch gen"))?;
        let epoch_key = auth
            .active_epoch_key
            .ok_or(BlobFetchError::AuthUnavailable("missing active epoch key"))?;
        let sign_bytes = blob_auth_sign_bytes(
            &board_binding,
            local_endpoint_id.as_bytes(),
            remote_endpoint_id.as_bytes(),
            epoch_gen,
            &stream_nonce,
        );
        let sig = dev_key.sign(&sign_bytes);
        (
            Some(RestrictedBlobAuth {
                device_id: dev_key.id(),
                epoch_gen,
                sig: sig.to_vec(),
            }),
            epoch_key,
        )
    } else {
        (None, board_secret_stream_key(&auth.board_secret))
    };

    let payload = BlobAuthPayload {
        transport_version: LARGE_FILE_TRANSPORT_VERSION,
        stream_nonce,
        restricted_auth,
    };
    let payload_bytes =
        postcard::to_allocvec(&payload).map_err(|e| BlobFetchError::Transport(e.to_string()))?;
    let sealed_auth = auth.cipher.seal_aad(&payload_bytes, &topic);
    let open = BlobStreamOpen { topic, sealed_auth };
    let open_bytes =
        postcard::to_allocvec(&open).map_err(|e| BlobFetchError::Transport(e.to_string()))?;
    write_len_prefixed(send, &open_bytes)
        .await
        .map_err(BlobFetchError::Transport)?;

    let reply_bytes = read_len_prefixed(recv, MAX_HANDSHAKE_REPLY_BYTES)
        .await
        .map_err(BlobFetchError::Transport)?
        .ok_or_else(|| BlobFetchError::Transport("unexpected EOF during handshake".into()))?;
    let reply: BlobHandshakeReply =
        postcard::from_bytes(&reply_bytes).map_err(|_| BlobFetchError::Verify(BlobError::WireDecode))?;

    match reply {
        BlobHandshakeReply::Ready { .. } => Ok((stream_key, stream_nonce, board_binding)),
        BlobHandshakeReply::Denied { reason } => Err(BlobFetchError::Denied(reason)),
    }
}

async fn write_len_prefixed(send: &mut SendStream, bytes: &[u8]) -> Result<(), String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "frame too large".to_string())?;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    send.write_all(bytes).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn read_len_prefixed(recv: &mut RecvStream, max_len: usize) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        return Err(format!("blob frame length {len} exceeds max {max_len}"));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(buf))
}

async fn write_handshake_reply(
    send: &mut SendStream,
    reply: &BlobHandshakeReply,
) -> Result<(), String> {
    let bytes = postcard::to_allocvec(reply).map_err(|e| e.to_string())?;
    write_len_prefixed(send, &bytes).await
}

async fn send_sealed_request(
    send: &mut SendStream,
    key: &[u8; 32],
    board_binding: &[u8; 32],
    stream_nonce: &[u8; 24],
    seq: &mut u64,
    req: &BlobRequest,
) -> Result<(), String> {
    let plain = postcard::to_allocvec(req).map_err(|e| e.to_string())?;
    let aad = blob_frame_aad(board_binding, stream_nonce, BlobDirection::ClientToServer, *seq);
    let ct = seal_blob_frame(key, stream_nonce, BlobDirection::ClientToServer, *seq, &aad, &plain)
        .map_err(|e| e.to_string())?;
    *seq = seq.saturating_add(1);
    write_len_prefixed(send, &ct).await
}

async fn send_sealed_response(
    send: &mut SendStream,
    key: &[u8; 32],
    board_binding: &[u8; 32],
    stream_nonce: &[u8; 24],
    seq: &mut u64,
    resp: &BlobResponse,
) -> Result<(), String> {
    let plain = postcard::to_allocvec(resp).map_err(|e| e.to_string())?;
    let aad = blob_frame_aad(board_binding, stream_nonce, BlobDirection::ServerToClient, *seq);
    let ct = seal_blob_frame(key, stream_nonce, BlobDirection::ServerToClient, *seq, &aad, &plain)
        .map_err(|e| e.to_string())?;
    *seq = seq.saturating_add(1);
    write_len_prefixed(send, &ct).await
}

async fn recv_sealed_response(
    recv: &mut RecvStream,
    key: &[u8; 32],
    board_binding: &[u8; 32],
    stream_nonce: &[u8; 24],
    seq: &mut u64,
) -> Result<BlobResponse, BlobFetchError> {
    let ct = read_len_prefixed(recv, MAX_WIRE_FRAME_BYTES + 64)
        .await
        .map_err(BlobFetchError::Transport)?
        .ok_or_else(|| BlobFetchError::Transport("unexpected EOF reading blob response".into()))?;
    let aad = blob_frame_aad(board_binding, stream_nonce, BlobDirection::ServerToClient, *seq);
    let plain = open_blob_frame(key, stream_nonce, BlobDirection::ServerToClient, *seq, &aad, &ct)
        .map_err(BlobFetchError::Verify)?;
    *seq = seq.saturating_add(1);
    postcard::from_bytes(&plain).map_err(|_| BlobFetchError::Verify(BlobError::WireDecode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::security::identity::{Role, TrustLog};

    fn snapshot_from_trust(trust: &TrustLog) -> BoardAuthSnapshot {
        let board = BoardSecret::generate_bound([0x42; 32]);
        let binding = BoardBinding::from_secret(&board);
        let readable_devices = trust
            .devices()
            .into_iter()
            .filter(|(_, role)| role.can_read())
            .map(|(id, _)| id)
            .collect();
        BoardAuthSnapshot {
            board_secret: board,
            board_binding: binding,
            cipher: board.mesh_cipher(),
            is_restricted: true,
            readable_devices,
            active_epoch_gen: Some(1),
            active_epoch_key: Some([0x11; 32]),
            active_blobs: HashMap::new(),
        }
    }

    #[test]
    fn blob_auth_allows_admin_member_viewer_and_rejects_drop_and_unknown() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let viewer = DeviceKey::generate();
        let dropper = DeviceKey::generate();
        let stranger = DeviceKey::generate();

        let mut trust = TrustLog::new();
        trust.set_board(BoardBinding::legacy([0x42; 32]));
        assert!(trust.apply(founder.genesis()));
        assert!(trust.apply(founder.grant(member.id(), Role::Member, [1; 16])));
        assert!(trust.apply(founder.grant(viewer.id(), Role::Viewer, [2; 16])));
        assert!(trust.apply(founder.grant_drop(
            dropper.id(),
            "drop-aabbccdd/".to_string(),
            [3; 16],
        )));

        let snap = snapshot_from_trust(&trust);
        assert!(snap.can_read(&founder.id()), "Admin must be allowed to read blobs");
        assert!(snap.can_read(&member.id()), "Member must be allowed to read blobs");
        assert!(snap.can_read(&viewer.id()), "Viewer must be allowed to read blobs");
        assert!(!snap.can_read(&dropper.id()), "Drop must be rejected from reading blobs");
        assert!(!snap.can_read(&stranger.id()), "Unknown device must be rejected");
    }
}
