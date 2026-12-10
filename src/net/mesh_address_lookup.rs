use std::collections::{hash_map::Entry, HashMap};
use std::future::ready;
use std::sync::{Arc, RwLock};

use futures_util::stream::{self, BoxStream, StreamExt};
use iroh::address_lookup::{AddressLookup, Error, Item};
use iroh::{EndpointAddr, EndpointId};
use riftpipe_core::rendezvous::{RESOLVE_UNDIALABLE_GAPS_MS, TICK_MS};
use tokio::sync::watch;
use tokio::time::{timeout_at, Duration, Instant};

/// Cover the 2, 5 and 10 s quick resolves, plus one tick for the last resolve.
/// Iroh won't start a fresh lookup (including other services) while ours is open.
const RELAY_UPDATE_WINDOW: Duration = {
    let [first, second, last] = RESOLVE_UNDIALABLE_GAPS_MS;
    Duration::from_millis(first + second + last + TICK_MS)
};

/// Native mesh address book. If a board-record producer is active, emit an IP-only
/// address immediately and watch for its first relay during the quick retry window.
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
    /// Keep the returned guard alive only while a board-record backend can
    /// produce updates. Dropping it also ends existing waits for a relay.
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
        let Some(mut producer) = producer.filter(|p| wait_for_relay && p.has_changed().is_ok())
        else {
            return Some(initial.boxed());
        };
        let deadline = Instant::now() + RELAY_UPDATE_WINDOW;
        let relay = stream::once(async move {
            tokio::select! {
                res = timeout_at(deadline, updates.wait_for(|addr| addr.relay_urls().next().is_some())) => {
                    let addr = res.ok()?.ok()?.clone();
                    Some(Ok(lookup_item(addr)))
                }
                _ = producer.changed() => None,
            }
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
        let _producer = lookup.start_relay_updates();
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
}
