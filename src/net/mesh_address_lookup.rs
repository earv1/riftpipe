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
#[derive(Clone, Debug, Default)]
pub struct MeshAddressLookup {
    state: Arc<RwLock<LookupState>>,
}

#[derive(Debug, Default)]
struct LookupState {
    entries: HashMap<EndpointId, watch::Sender<EndpointAddr>>,
    relay_producer: Option<watch::Receiver<()>>,
}

impl MeshAddressLookup {
    /// Keep the returned guard alive until the quick resolves are done or the
    /// producer stops. Dropping it ends waits that did not receive a relay.
    pub fn start_relay_updates(&self) -> impl Send + 'static {
        let (producer, receiver) = watch::channel(());
        self.state
            .write()
            .expect("mesh address book poisoned")
            .relay_producer = Some(receiver);
        producer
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
        let (mut updates, producer) = {
            let state = self.state.read().expect("mesh address book poisoned");
            (
                state.entries.get(&id)?.subscribe(),
                state.relay_producer.clone(),
            )
        };
        let addr = updates.borrow_and_update().clone();
        let wait_for_relay = addr.ip_addrs().next().is_some() && addr.relay_urls().next().is_none();
        let initial = stream::iter([Ok(lookup_item(addr))]);
        let Some(mut producer) = producer.filter(|_| wait_for_relay) else {
            return Some(initial.boxed());
        };
        let deadline = Instant::now() + RELAY_UPDATE_HARD_CAP;
        let relay = stream::once(async move {
            let update = tokio::select! {
                biased;
                _ = sleep_until(deadline) => return None,
                res = updates.wait_for(|addr| addr.relay_urls().next().is_some()) => Some(res.ok()?.clone()),
                _ = producer.changed() => None,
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
}
