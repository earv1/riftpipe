mod chunking;
mod images;
mod provenance;
mod read_requests;
mod record_sync;
mod scoped_hello;
mod sync_core;
mod tombstones;
mod wal_sync;
mod wire_compat;

use super::wire::Origin;
use super::*;

/// Full two-way state exchange between two peers (the handshake).
fn sync(x: &mut Syncer, y: &mut Syncer) {
    let (xh, yh) = (x.hello(), y.hello());
    let (_, from_y) = y.apply(xh);
    let (_, from_x) = x.apply(yh);
    for m in from_y {
        let _ = x.apply(m);
    }
    for m in from_x {
        let _ = y.apply(m);
    }
}

/// A wire round-trip copy (as a peer would receive it).
fn dup(m: &SyncMsg) -> SyncMsg {
    postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
}


fn delete_ids(m: &SyncMsg) -> Vec<u64> {
    match m {
        SyncMsg::Delete { ids, .. } => ids.clone(),
        _ => panic!("expected a Delete"),
    }
}

fn msg_origin(m: &SyncMsg) -> Origin {
    match m {
        SyncMsg::TextDelta { origin, .. } | SyncMsg::Delete { origin, .. } => origin.clone(),
        _ => panic!("expected a TextDelta or Delete"),
    }
}

