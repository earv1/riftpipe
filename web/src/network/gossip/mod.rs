//! Gossip-mesh transport for the browser: a shared file tree is an **iroh-gossip topic**, and
//! peers broadcast `SyncMsg`s epidemically — no fixed hub, the swarm self-organizes
//! and survives any peer leaving. The N-peer-safe merge in `riftpipe_core::sync`
//! handles convergence; this module is just the transport + membership.
//!
//! Topology: the topic is `H(board secret)` (32 bytes), so everyone opening the
//! same share link lands on the same topic — and a stranger who only knows the
//! host's public key cannot derive it (see `core::crypto` / `SECURITY.md`). A
//! joiner seeds the host's address (from the ticket) into a memory lookup and
//! bootstraps off it; after that, gossip membership spreads and the host is no
//! longer special. Every frame is AEAD-sealed with a key derived from the same
//! secret, so the relay and non-holders see only ciphertext.
//!
//! A restarted peer re-dials its remembered peers; total neighbor loss retries
//! with backoff; NeighborUp sends a swarm-wide Hello so a one-sided reconnect
//! pulls the other side's missed edits (`neighbor_up_catchup`).
//!
//! Discovery (`setDiscovery`, see `crate::network::rendezvous`): in `n0` mode (default) the
//! endpoint publishes/resolves via n0 DNS; in `dht`/`both` a board-record task
//! publishes this peer into the sealed board record on pkarr relays and resolves
//! it at join time and on total neighbor loss.
//!
//! Periodic anti-entropy (`core::antientropy`): a jittered, backing-off `Hello`
//! to direct neighbors repairs any dropped broadcast; gossip `Lagged`, a dropped
//! partial chunked message, or a shed queued message force a round, and a round
//! goes swarm-wide once a neighbor left `AE_ESCALATE_AFTER` rounds unanswered.
//! Replies to a `Hello` go swarm-wide (see `SyncMsg::Hello`). Every send
//! goes through ONE ordered outbound queue (`core::outqueue`) drained by one
//! task, so a message's chunk frames go out back-to-back and a queued LWW update
//! is replaced by a newer one for the same path. `meshStats()` reports both.

mod auth;
mod loop_driver;
mod node;
mod session;
mod store;
mod text_recovery;

#[cfg(test)]
mod tests;

pub use auth::Auth;
pub use node::{topic_of, Mesh, Node};
pub use session::{
    accept_claim_delegation, connected_peers, mesh_catch_up_held_topic, mesh_caught_up_topic,
    mesh_resync, mesh_stats, mesh_status, protocol_status, routing_map, GossipTreeSync,
};
#[cfg(test)]
pub(crate) use session::gossip_agent;
pub(crate) use session::{
    active_add_server, active_approve_invite, active_auth_state, active_claim_ready,
    active_claim_with_passkey, active_grant, active_honors_invite, active_link_by_passkey,
    active_lock, active_locked, active_may_answer_invite, active_may_make_invite, active_members,
    active_passkey_link_ask, active_pending_requests, active_remove_server, active_request_access,
    active_revoke, active_server_status, active_session, active_set_access, clear_active,
    device_gossip_agent, is_active, set_active, try_held_disk, try_is_tombstoned, try_observe_wal,
    try_produce_text, try_push_delete, try_push_image, try_push_lww, try_push_text, try_push_wal,
    try_push_wal_snapshot, try_wal_entries,
};
pub(crate) use store::{
    legacy_trust_founder, load_hex_postcard, load_peer_book, store_hex_postcard,
};
