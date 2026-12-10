use std::collections::{hash_map::Entry, HashMap};
use std::future::ready;
use std::sync::{Arc, RwLock};

use futures_util::stream::{self, BoxStream, StreamExt};
use iroh::address_lookup::{AddressLookup, Error, Item};
use iroh::{EndpointAddr, EndpointId};
use tokio::sync::watch;

/// Native mesh address book. With board discovery enabled, emit an IP-only
/// address immediately, then deliver its first relay to the same lookup stream.
/// Iroh uses subsequent results in the pending QUIC handshake; a new gossip
/// join request alone does not refresh a dial already in flight.
#[derive(Clone, Debug)]
pub struct MeshAddressLookup {
    entries: Arc<RwLock<HashMap<EndpointId, watch::Sender<EndpointAddr>>>>,
    wait_for_relay: bool,
}

impl MeshAddressLookup {
    pub fn new(wait_for_relay: bool) -> Self {
        Self {
            entries: Arc::default(),
            wait_for_relay,
        }
    }

    pub fn add_endpoint_addr(&self, addr: EndpointAddr) {
        let mut entries = self.entries.write().expect("mesh address book poisoned");
        match entries.entry(addr.id) {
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
        let mut updates = self
            .entries
            .read()
            .expect("mesh address book poisoned")
            .get(&id)?
            .subscribe();
        let addr = updates.borrow_and_update().clone();
        let wait_for_relay = self.wait_for_relay
            && addr.ip_addrs().next().is_some()
            && addr.relay_urls().next().is_none();
        let initial = stream::iter([Ok(lookup_item(addr))]);
        if !wait_for_relay {
            return Some(initial.boxed());
        }
        let relay = stream::once(async move {
            let addr = updates
                .wait_for(|addr| addr.relay_urls().next().is_some())
                .await
                .ok()?
                .clone();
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
        let lookup = MeshAddressLookup::new(true);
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
}
