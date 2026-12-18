//! Peer transports and discovery: the WebRTC data-plane link, the relay-only
//! iroh link, the board rendezvous record and the gossip mesh.

pub mod gossip;
pub mod iroh_link;
/// Board rendezvous record for browser peers (`setDiscovery`) — find peers with no n0 DNS.
pub mod rendezvous;
pub mod webrtc;
