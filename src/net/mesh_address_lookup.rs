use std::collections::{hash_map::Entry, HashMap};
use std::future::ready;
use std::sync::{Arc, RwLock};

use futures_util::stream::{self, BoxStream, StreamExt};
use iroh::address_lookup::{AddressLookup, Error, Item};
use iroh::{EndpointAddr, EndpointId};
use tokio::sync::watch;
use tokio::time::{sleep_until, Duration, Instant};

use super::transport::MESH_QUIC_IDLE_TIMEOUT;

/// End before the idle timeout used by the mesh's unanswered QUIC handshake
/// (`transport::mesh_quic_config`), leaving a second for iroh to drain the stream.
/// Iroh's `remote_state::State::trigger_address_lookup` won't rerun resolvers while it is open.
pub(super) const RELAY_UPDATE_HARD_CAP: Duration = MESH_QUIC_IDLE_TIMEOUT.saturating_sub(Duration::from_secs(1));

/// Native mesh address book. Emit an IP-only address immediately and watch
/// for its first relay while rendezvous is in its quick-resolve phase.
/// Iroh uses subsequent results in the pending QUIC handshake; a new gossip
/// join request alone does not refresh a dial already in flight.
#[derive(Clone, Debug)]
pub struct MeshAddressLookup {
    state: Arc<RwLock<LookupState>>,
    active_relay_producers: Arc<watch::Sender<usize>>,
}

impl Default for MeshAddressLookup {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(LookupState::default())),
            active_relay_producers: Arc::new(watch::Sender::new(0)),
        }
    }
}

#[derive(Debug, Default)]
struct LookupState {
    entries: HashMap<EndpointId, watch::Sender<EndpointAddr>>,
}

struct RelayUpdatesGuard {
    active_relay_producers: Arc<watch::Sender<usize>>,
}

impl Drop for RelayUpdatesGuard {
    fn drop(&mut self) {
        self.active_relay_producers.send_modify(|n| {
            *n = n.saturating_sub(1);
        });
    }
}

impl MeshAddressLookup {
    /// Keep the returned guard alive until the quick resolves are done or the
    /// producer stops. Overlapping guards are reference-counted; waits that did
    /// not receive a relay end only once all active guards have been dropped.
    pub fn start_relay_updates(&self) -> impl Send + 'static {
        self.active_relay_producers.send_modify(|n| *n += 1);
        RelayUpdatesGuard {
            active_relay_producers: Arc::clone(&self.active_relay_producers),
        }
    }

    pub fn add_endpoint_addr(&self, addr: EndpointAddr) {
        let mut state = self.state.write().expect("mesh address book poisoned");
        match state.entries.entry(addr.id) {
            Entry::Occupied(entry) => {
                entry.get().send_if_modified(|known| {
                    let old_len = known.addrs.len();
                    known.addrs.extend(addr.addrs);
                    known.addrs.len() != old_len
                });
            }
            Entry::Vacant(entry) => {
                entry.insert(watch::Sender::new(addr));
            }
        }
    }
}

impl AddressLookup for MeshAddressLookup {
    fn resolve(&self, id: EndpointId) -> Option<BoxStream<'static, Result<Item, Error>>> {
        let mut updates = {
            let state = self.state.read().expect("mesh address book poisoned");
            state.entries.get(&id)?.subscribe()
        };
        let mut active_producers = self.active_relay_producers.subscribe();
        let addr = updates.borrow_and_update().clone();
        let wait_for_relay = addr.ip_addrs().next().is_some()
            && addr.relay_urls().next().is_none()
            && *active_producers.borrow_and_update() > 0;
        let initial = stream::iter([Ok(lookup_item(addr))]);
        if !wait_for_relay {
            return Some(initial.boxed());
        }
        let deadline = Instant::now() + RELAY_UPDATE_HARD_CAP;
        let relay = stream::once(async move {
            let update = tokio::select! {
                biased;
                _ = sleep_until(deadline) => return None,
                res = updates.wait_for(|addr| addr.relay_urls().next().is_some()) => Some(res.ok()?.clone()),
                _ = active_producers.wait_for(|&n| n == 0) => None,
            };
            // The final resolve can add the relay and end the phase together.
            let addr = update.unwrap_or_else(|| updates.borrow().clone());
            addr.relay_urls().next()?;
            Some(Ok(lookup_item(addr)))
        })
        .filter_map(ready);
        Some(initial.chain(relay).boxed())
    }
}

fn lookup_item(addr: EndpointAddr) -> Item {
    Item::new(addr.into(), "riftpipe-mesh", None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn lan_only_lookup_delivers_first_relay_to_existing_stream() {
        let id = iroh::SecretKey::generate().public();
        let lan = EndpointAddr::new(id).with_ip_addr("192.168.1.2:4242".parse().unwrap());
        let relay: iroh::RelayUrl = "https://relay.example/".parse().unwrap();
        let lookup = MeshAddressLookup::default();
        let producer = lookup.start_relay_updates();
        lookup.add_endpoint_addr(lan.clone());
        let mut stream = lookup.resolve(id).unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap().into_endpoint_addr(),
            lan
        );
        assert!(
            stream.next().now_or_never().is_none(),
            "lookup stays open for the first relay"
        );
        lookup.add_endpoint_addr(EndpointAddr::new(id).with_relay_url(relay.clone()));
        drop(producer);
        assert_eq!(
            stream.next().await.unwrap().unwrap().into_endpoint_addr(),
            lan.with_relay_url(relay)
        );
        assert!(
            stream.next().await.is_none(),
            "lookup ends once it has a relay"
        );
    }

    #[tokio::test]
    async fn stopping_the_producer_ends_existing_and_future_waits() {
        let id = iroh::SecretKey::generate().public();
        let lookup = MeshAddressLookup::default();
        lookup.add_endpoint_addr(
            EndpointAddr::new(id).with_ip_addr("192.168.1.2:4242".parse().unwrap()),
        );
        let producer = lookup.start_relay_updates();
        let mut stream = lookup.resolve(id).unwrap();
        assert!(stream.next().await.is_some());
        assert!(stream.next().now_or_never().is_none());
        drop(producer);
        assert!(matches!(stream.next().now_or_never(), Some(None)));
        assert_eq!(lookup.resolve(id).unwrap().count().now_or_never(), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_producer_cannot_keep_a_lookup_open_and_the_next_lookup_gets_the_late_relay() {
        let id = iroh::SecretKey::generate().public();
        let lookup = MeshAddressLookup::default();
        lookup.add_endpoint_addr(
            EndpointAddr::new(id).with_ip_addr("192.168.1.2:4242".parse().unwrap()),
        );
        let _producer = lookup.start_relay_updates();
        let mut stream = lookup.resolve(id).unwrap();
        assert!(stream.next().await.is_some());
        tokio::time::advance(RELAY_UPDATE_HARD_CAP - Duration::from_secs(1)).await;
        assert!(stream.next().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(2)).await;
        let relay: iroh::RelayUrl = "https://relay.example/".parse().unwrap();
        lookup.add_endpoint_addr(EndpointAddr::new(id).with_relay_url(relay.clone()));
        assert!(matches!(stream.next().now_or_never(), Some(None)));
        let mut next = lookup.resolve(id).unwrap();
        let item = next.next().await.unwrap().unwrap();
        assert_eq!(item.relay_urls().next(), Some(&relay));
        assert!(matches!(next.next().now_or_never(), Some(None)));
    }

    #[tokio::test]
    async fn overlapping_producers_keep_resolve_open_until_all_drop() {
        let id = iroh::SecretKey::generate().public();
        let lan = EndpointAddr::new(id).with_ip_addr("192.168.1.2:4242".parse().unwrap());
        let relay: iroh::RelayUrl = "https://relay.example/".parse().unwrap();
        let lookup = MeshAddressLookup::default();
        lookup.add_endpoint_addr(lan.clone());

        let producer_a = lookup.start_relay_updates();
        let producer_b = lookup.start_relay_updates();

        let mut stream = lookup.resolve(id).unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap().into_endpoint_addr(),
            lan
        );
        assert!(stream.next().now_or_never().is_none());

        // Dropping producer B while producer A is still active must NOT close resolve().
        drop(producer_b);
        assert!(
            stream.next().now_or_never().is_none(),
            "resolve must stay open while another producer is still active"
        );

        // Producer A can still deliver the relay address to the open resolve stream.
        lookup.add_endpoint_addr(EndpointAddr::new(id).with_relay_url(relay.clone()));
        assert_eq!(
            stream.next().await.unwrap().unwrap().into_endpoint_addr(),
            lan.with_relay_url(relay)
        );
        assert!(stream.next().await.is_none());

        // Another resolve without a relay stays open until producer A also drops.
        let id2 = iroh::SecretKey::generate().public();
        lookup.add_endpoint_addr(
            EndpointAddr::new(id2).with_ip_addr("192.168.1.3:4242".parse().unwrap()),
        );
        let mut stream2 = lookup.resolve(id2).unwrap();
        assert!(stream2.next().await.is_some());
        assert!(stream2.next().now_or_never().is_none());
        drop(producer_a);
        assert!(matches!(stream2.next().now_or_never(), Some(None)));
        assert_eq!(lookup.resolve(id2).unwrap().count().now_or_never(), Some(1));
    }
}
