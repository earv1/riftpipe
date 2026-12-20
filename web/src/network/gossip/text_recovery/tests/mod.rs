use super::*;
use crate::network::gossip::auth::{storage_error, Auth};
use crate::network::gossip::loop_driver::Out;
use crate::network::gossip::session::device_gossip_agent;
use crate::network::gossip::store::{LateLease, LateLockGrant, TrustAction};
use crate::storage::opfs;
use crate::sync::recovery::{with_recovery_lock, SessionRebirths};
use riftpipe_core::{
    network::reconnect::PeerBook,
    security::crypto::generate_secret,
    security::identity::{BoardBinding, DeviceKey, TrustLog},
    sync::outqueue::OutQueue,
    sync::recovery::RevokeIntent,
    sync::session::{MeshEffect, MeshInput, MeshSession, MeshSessionConfig},
    sync::{Change, MeshAssembler, MeshMsg, SyncMsg, Syncer},
};
use std::cell::RefCell;
use std::rc::Rc;

mod catch_up;
mod recovery;
mod resync;


const CARD: &str = "card.md";
const OLD: &str = "hello world\n";

struct Tab {
    lane: Rc<MeshText>,
    _session: Rc<()>,
    lease: Option<LateLease>,
    changes: Rc<RefCell<Vec<Change>>>,
}

impl Tab {
    fn new(topic: [u8; 32], key: DeviceKey, cache: Syncer) -> Self {
        Self::with_link(topic, key, cache, false)
    }

    /// A tab whose session `joined` the board by a link (see `MeshText::joined`).
    fn with_link(topic: [u8; 32], key: DeviceKey, cache: Syncer, joined: bool) -> Self {
        let session = Rc::new(());
        let changes = Rc::new(RefCell::new(Vec::new()));
        let captured = changes.clone();
        let (wake, _) = futures_channel::mpsc::unbounded();
        let mesh = Rc::new(RefCell::new(MeshSession::new(
            MeshSessionConfig {
                my_id: [9; 32],
                bootstrap: None,
                seed: 1,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new(topic),
        )));
        let lane = Rc::new(MeshText::new(
            topic,
            Rc::new(RefCell::new(cache)),
            Rc::new(RefCell::new(Auth::new(key, BoardBinding::legacy(topic)))),
            mesh,
            Rc::downgrade(&session),
            Rc::new(std::cell::Cell::new(false)),
            Out {
                q: Rc::new(RefCell::new(OutQueue::new())),
                wake,
            },
            Rc::new(move |change| captured.borrow_mut().push(change)),
            SessionRebirths::default(),
            joined,
            [9; 32],
        ));
        Self {
            lane,
            _session: session,
            lease: None,
            changes,
        }
    }

    fn start_lease(
        &mut self,
    ) -> impl std::future::Future<Output = Option<LateLockGrant>> + 'static {
        let (lease, grant) =
            LateLease::start(self.lane.topic, self.lane.holds_compensator.clone());
        assert!(self.lease.replace(lease).is_none());
        grant
    }

    async fn hold_lease(&mut self) {
        assert_eq!(self.start_lease().await, Some(LateLockGrant::Free));
    }

    async fn event(&self, msg: Option<SyncMsg>, publish: Publish) {
        self.lane
            .clone()
            .process(
                TrustAction::Refresh,
                msg.map(MeshMsg::Sync),
                Some([19; 32]),
                publish,
            )
            .await
            .unwrap();
    }

    fn drain(&self) -> Vec<SyncMsg> {
        while self.lane.mesh.borrow().has_pending_bulk() {
            let effects = self.lane.mesh.borrow_mut().handle(MeshInput::PaceTick {
                out_queued_bytes: self.lane.out.queued_bytes(),
            });
            for eff in effects {
                if let MeshEffect::SendBulk { items } = eff {
                    for (scope, key, msg) in items {
                        if let Some(mm) = self.lane.au.borrow().sign(msg) {
                            self.lane.out.push_bulk(scope, key, &mm);
                        }
                    }
                }
            }
            if !self.lane.mesh.borrow().has_pending_bulk() {
                break;
            }
            if self.lane.out.queued_bytes() >= riftpipe_core::sync::pacer::PACE_QUEUE_HIGH_WATERMARK {
                break;
            }
        }
        let mut assembler = MeshAssembler::new();
        let mut out = Vec::new();
        while let Some((_, frames)) = self.lane.out.q.borrow_mut().pop() {
            for frame in frames {
                if let Some(MeshMsg::Sync(message)) = assembler.feed(&frame) {
                    out.push(message);
                }
            }
        }
        out
    }
}

fn delta(s: &Syncer) -> SyncMsg {
    s.current_path_reply(CARD)
        .into_iter()
        .find(|m| matches!(m, SyncMsg::TextDelta { .. }))
        .unwrap()
}

async fn fixture(equal: bool, first_card: bool) -> ([u8; 32], [u8; 32], Syncer, SyncMsg) {
    fixture_on(generate_secret(), equal, first_card).await
}

async fn fixture_on(
    topic: [u8; 32],
    equal: bool,
    first_card: bool,
) -> ([u8; 32], [u8; 32], Syncer, SyncMsg) {
    let key = DeviceKey::generate();
    let seed = key.seed();
    let device = key.id();
    let removed = DeviceKey::generate().id();
    let mut revoker = Syncer::new(device_gossip_agent(&key));
    let mut author = Syncer::new(riftpipe_core::security::provenance::device_agent(&removed, 1));
    let mut relay = Syncer::new("teammate");
    if first_card {
        relay.local_text(CARD, OLD).unwrap();
    } else {
        revoker.local_text(CARD, OLD).unwrap();
        relay.receive(delta(&revoker));
    }
    author.receive(delta(&relay));
    author.local_text(CARD, "world\n").unwrap();
    if equal {
        author.local_text(CARD, OLD).unwrap();
    } else if !first_card {
        relay.local_text(CARD, "hello world\nteammate\n").unwrap();
    }
    relay.receive(delta(&author));
    let revoke = RevokeIntent::new(
        key.revoke(removed, [1; 16]),
        revoker.snapshot_revoked(removed),
    );
    let old = revoker.durable(CARD);
    with_recovery_lock(topic, move |lock| async move {
        if let Some(old) = old {
            opfs::write_record_checked(&topic, &old).await?;
            opfs::write_text_path_checked(&topic, CARD, OLD).await?;
        }
        lock.update(device, move |s| {
            let id = revoke.id;
            s.prepare_revoke(revoke, &TrustLog::new())
                .map_err(storage_error)?;
            s.finish_revoke(id).map_err(storage_error)
        })
        .await
    })
    .await
    .unwrap();
    (topic, seed, revoker, delta(&relay))
}

fn contains_card(message: &SyncMsg) -> bool {
    message.path() == Some(CARD)
        || matches!(message, SyncMsg::Hello { versions, lww_versions }
        if versions.iter().any(|(path, _)| path == CARD) || lww_versions.iter().any(|(path, _)| path == CARD))
}


