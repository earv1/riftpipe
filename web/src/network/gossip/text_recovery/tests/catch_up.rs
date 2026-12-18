use super::{Tab, CARD, OLD};
use crate::network::gossip::auth::CLAIM_SYNCING_ERROR;
use crate::network::gossip::loop_driver::{
    auth_catchup, catch_up_on_event, AuthCompletes, CatchUpSource, LaneResults, LaneTag,
};
use crate::network::gossip::session::{device_gossip_agent, lane_trust};
use crate::network::gossip::store::TrustAction;
use crate::network::gossip::text_recovery::Publish;
use crate::storage::opfs;
use crate::sync::recovery::{self, with_recovery_lock};
use iroh::SecretKey;
use iroh_gossip::Event;
use riftpipe_core::{
    security::crypto::generate_secret,
    security::epoch::AccessMode,
    security::identity::DeviceKey,
    security::passkey::PasskeyCredential,
    sync::antientropy::AntiEntropy,
    sync::outqueue::Scope,
    sync::{MeshAssembler, MeshMsg, SyncMsg, Syncer},
};
use std::rc::Rc;
use wasm_bindgen_test::wasm_bindgen_test;

/// `lockBoard()` on a board this session joined by a link refuses until the session has
/// caught up with the link's host (tk_b5b0eccc): a claim before the host's auth log arrives
/// forks the device off a board the host's side may have claimed. A passkey claim waits
/// too. The host's own session, and a joined one that has caught up, claim at once; a
/// joined one that has heard the board is claimed gets the usual `false`.
#[wasm_bindgen_test]
async fn a_joined_session_claims_only_once_caught_up_with_the_host() {
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
    assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
    let cred = PasskeyCredential {
        id: vec![1; 16],
        alg: riftpipe_core::security::passkey::ALG_EDDSA,
        public_key: vec![2; 32],
        rp_id: "localhost".into(),
    };
    let refused = lane_trust(joined.lane.clone(), TrustAction::ClaimPasskey(cred)).await;
    assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
    assert!(!joined.lane.au.borrow().locked(), "nothing was claimed");

    joined.lane.caught_up.set(true);
    assert!(lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "caught up with an open board: it claims");
    assert!(joined.lane.au.borrow().is_author());

    let host = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("host"));
    assert!(lane_trust(host.lane.clone(), TrustAction::Claim).await.unwrap(), "the host's session never waits");

    let heard = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("heard"), true);
    let owner = DeviceKey::generate();
    heard.lane.clone().process(TrustAction::Receive(owner.genesis()), None, None, Publish::None).await.unwrap();
    assert!(!lane_trust(heard.lane.clone(), TrustAction::Claim).await.unwrap(), "a claimed board: no claim, no error");
    assert_eq!(heard.lane.au.borrow().trust().founder(), Some(owner.id()));
}

/// What `tab` has queued to send, decoded (any kind of message).
fn sent_messages(tab: &Tab) -> Vec<MeshMsg> {
    let mut assembler = MeshAssembler::new();
    let mut out = Vec::new();
    while let Some((_, frames)) = tab.lane.out.q.borrow_mut().pop() {
        out.extend(frames.iter().filter_map(|frame| assembler.feed(frame)));
    }
    out
}

/// `peer`'s catch-up for a new neighbor (`Publish::Neighbor`), as it sends it.
async fn neighbor_catchup_of(peer: &Tab, id: [u8; 32]) -> Vec<MeshMsg> {
    sent_messages(peer);
    peer.lane.clone().process(TrustAction::Refresh, None, None, Publish::Neighbor(id)).await.unwrap();
    sent_messages(peer)
}

/// Deliver `messages`, sent straight to `tab` by peer `from`, as the receive loop does: an
/// `AuthComplete` is noted in `auth_completes`; the rest go through the lane, and their Hellos
/// count for catch-up when `from` is a [`CatchUpSource`] (the link's host being `host`). Then
/// give a confirmation the time it needs.
async fn hear_from(tab: &Tab, from: [u8; 32], host: [u8; 32], messages: Vec<MeshMsg>, auth_completes: &mut AuthCompletes) {
    let (mut ae, mut results) = (AntiEntropy::new(0, 1), LaneResults::default());
    for message in messages {
        let (action, incoming) = match message {
            MeshMsg::AuthComplete { id, founder } => {
                auth_completes.note(from, true, tab.lane.my_id, id, founder);
                continue;
            }
            MeshMsg::Version { .. } | MeshMsg::Presence { .. } | MeshMsg::Chunk { .. } | MeshMsg::AuthCompleteRequest => continue,
            MeshMsg::Trust(e) => (TrustAction::Receive(e), None),
            other => (TrustAction::Refresh, Some(other)),
        };
        let (catch_up, losses) = (CatchUpSource::of(from, true, Some(host), auth_completes), auth_completes.losses);
        let result = tab.lane.clone().process(action, incoming, Some(from), Publish::None).await;
        let tag = LaneTag::Message { from, catch_up, losses };
        results.settle(&tab.lane, &mut ae, auth_completes, 0, tag, result.map(|(_, hellos)| hellos).map_err(|_| ()));
    }
    for _ in 0..100 {
        if tab.lane.caught_up() {
            return;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
}

/// The link's host is offline for good (tk_6c0785de). A joined session catches up with another
/// member that holds the board's full auth log, one that caught up itself, and may claim.
/// A joiner that never caught up doesn't count: it may not have heard the owner's claim.
/// (Each tab stands for a browser of its own, so each gets its own topic: one browser's
/// stores for a board belong to one device.)
#[wasm_bindgen_test]
async fn a_joined_session_claims_once_caught_up_with_a_member_holding_the_auth_log() {
    let (host, member, stray) = ([40; 32], [41; 32], [42; 32]);
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let mut auth_completes = AuthCompletes::default();

    let never_caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("stray"), true);
    assert!(!never_caught_up.lane.holds_full_auth_log());
    let catchup = neighbor_catchup_of(&never_caught_up, stray).await;
    assert!(!catchup.iter().any(|m| matches!(m, MeshMsg::AuthComplete { .. })), "it never says it holds the auth log");
    hear_from(&joined, stray, host, catchup, &mut auth_completes).await;
    assert!(!joined.lane.caught_up(), "only a never-caught-up joiner is online: still waiting");
    let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
    assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));

    let caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
    caught_up.lane.caught_up.set(true);
    assert!(caught_up.lane.holds_full_auth_log());
    let catchup = neighbor_catchup_of(&caught_up, member).await;
    let complete = catchup.iter().position(|m| matches!(m, MeshMsg::AuthComplete { id, founder: None } if *id == member));
    let hello = catchup.iter().position(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. })));
    assert!(complete.is_some() && complete < hello, "it says so ahead of its Hello: {complete:?} {hello:?}");
    hear_from(&joined, member, host, catchup, &mut auth_completes).await;
    assert!(joined.lane.caught_up(), "caught up with a member that holds the auth log");
    assert!(!joined.lane.claim_waits_for_catch_up());
    assert!(lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "an open board: it claims");
    assert!(joined.lane.au.borrow().is_author());
}

/// A peer from before `AuthComplete` never sends it, so it counts only as the link's host,
/// as it did before (tk_6c0785de).
#[wasm_bindgen_test]
async fn an_older_peer_counts_only_as_the_links_host() {
    let older = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("older"));
    let older_catchup = || async {
        let catchup = neighbor_catchup_of(&older, [43; 32]).await;
        catchup.into_iter().filter(|m| !matches!(m, MeshMsg::AuthComplete { .. })).collect::<Vec<_>>()
    };

    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    hear_from(&joined, [43; 32], [40; 32], older_catchup().await, &mut Default::default()).await;
    assert!(!joined.lane.caught_up(), "an older peer that isn't the link's host doesn't count");
    assert!(joined.lane.claim_waits_for_catch_up());

    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    hear_from(&joined, [43; 32], [43; 32], older_catchup().await, &mut Default::default()).await;
    assert!(joined.lane.caught_up(), "an older link host counts, as before");
}

/// A member's `AuthComplete` names its founder. One that knows a claim we haven't applied yet
/// doesn't count until we have: a claim in between would fork us off the owner's board.
#[wasm_bindgen_test]
fn a_member_that_knows_a_claim_counts_once_we_hold_it() {
    let (owner, stray) = (Some([50; 32]), Some([51; 32]));
    let unclaimed = CatchUpSource::AuthComplete { founder: None };
    assert!(unclaimed.counts(None) && unclaimed.counts(owner));
    let claimed = CatchUpSource::AuthComplete { founder: owner };
    assert!(!claimed.counts(None), "we haven't applied the owner's claim yet");
    assert!(claimed.counts(owner));
    assert!(!claimed.counts(stray), "we follow another claim: its Hellos say nothing about ours");
    assert!(CatchUpSource::Host.counts(None), "the link's host counts as before");

    let mut auth_completes = AuthCompletes::default();
    let (host, member, me) = (Some([60; 32]), [61; 32], [62; 32]);
    assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), None, "no AuthComplete, not the host");
    assert_eq!(CatchUpSource::of([60; 32], true, host, &auth_completes), Some(CatchUpSource::Host));
    assert_eq!(CatchUpSource::of([60; 32], false, host, &auth_completes), None, "relayed: not from the host itself");
    auth_completes.note(member, false, me, member, owner);
    auth_completes.note([60; 32], true, me, member, owner);
    auth_completes.note(me, true, me, me, None);
    assert!(auth_completes.founders.is_empty(), "relayed, naming another peer, or our own echo: ignored");
    auth_completes.note(member, true, me, member, owner);
    assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), Some(claimed));
    assert_eq!(CatchUpSource::of(member, false, host, &auth_completes), None, "relayed: not from the member itself");
    assert_eq!(CatchUpSource::of(member, true, None, &auth_completes), None, "a hosting session catches up with no one");
    auth_completes.forget(member);
    assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), None, "gone with its neighbor");
}

/// A member's `AuthComplete` lasts only while it stays our neighbor (review of #110). Member B
/// says the board is unclaimed, then leaves; the board gets claimed and B learns it; B comes
/// back, but only its Hello reaches us (its fresh `AuthComplete` and trust log are lost). A
/// joiner that forgot B on `NeighborDown` still waits; one that kept B's stale entry would
/// catch up as unclaimed and could claim, forking itself off the owner's board.
#[wasm_bindgen_test]
async fn a_members_auth_complete_goes_with_its_neighbor() {
    let member_endpoint = SecretKey::generate().public();
    let (host, member) = ([40; 32], *member_endpoint.as_bytes());
    let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
    b.lane.caught_up.set(true);
    let says_unclaimed = MeshMsg::AuthComplete { id: member, founder: None };
    let first = neighbor_catchup_of(&b, member).await;
    assert!(first.iter().any(|m| matches!(m, MeshMsg::AuthComplete { id, founder: None } if *id == member)));

    let (forgot, kept) = (
        Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("forgot"), true),
        Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("kept"), true),
    );
    let (mut forgot_completes, mut kept_completes) = (AuthCompletes::default(), AuthCompletes::default());
    let copy = |m: &MeshMsg| -> MeshMsg { postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap() };
    hear_from(&forgot, member, host, vec![copy(&says_unclaimed)], &mut forgot_completes).await;
    hear_from(&kept, member, host, vec![copy(&says_unclaimed)], &mut kept_completes).await;
    catch_up_on_event(&Event::NeighborDown(member_endpoint), &mut forgot_completes, &forgot.lane);

    let owner = DeviceKey::generate();
    for entry in [owner.genesis(), owner.set_access(AccessMode::LinkEditor, 1, [7; 16])] {
        b.lane.clone().process(TrustAction::Receive(entry), None, None, Publish::None).await.unwrap();
    }
    assert_eq!(b.lane.founder(), Some(owner.id()));
    let only_hello = || async {
        let again = neighbor_catchup_of(&b, member).await;
        assert!(again.iter().any(|m| matches!(m, MeshMsg::AuthComplete { founder: Some(_), .. })), "B now names the owner");
        let hello: Vec<MeshMsg> = again
            .into_iter()
            .filter(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_) | MeshMsg::Sealed(_)))
            .collect();
        assert!(!hello.is_empty(), "B sends a Hello");
        hello
    };

    hear_from(&kept, member, host, only_hello().await, &mut kept_completes).await;
    assert!(kept.lane.caught_up(), "a kept stale entry counts B's Hello as unclaimed: the hazard");
    hear_from(&forgot, member, host, only_hello().await, &mut forgot_completes).await;
    assert!(!forgot.lane.caught_up(), "B's Hello alone doesn't count once B was forgotten");
    assert!(forgot.lane.claim_waits_for_catch_up());
    let refused = lane_trust(forgot.lane.clone(), TrustAction::Claim).await;
    assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
}

/// `peer`'s answer to a neighbor's `MeshMsg::AuthCompleteRequest` (`Publish::AuthComplete`), as
/// it sends it, with its `AuthComplete` naming `id` (every test tab's own id is the same).
async fn auth_complete_answer_of(peer: &Tab, id: [u8; 32]) -> Vec<MeshMsg> {
    sent_messages(peer);
    peer.lane.clone().process(TrustAction::Refresh, None, None, Publish::AuthComplete).await.unwrap();
    let mut answer = sent_messages(peer);
    for m in &mut answer {
        if let MeshMsg::AuthComplete { id: sender, .. } = m {
            assert_eq!(*sender, peer.lane.my_id, "an AuthComplete names its sender");
            *sender = id;
        }
    }
    answer
}

/// Gossip `Lagged` drops every stored `AuthComplete` (tk_3956b458). Member B stays our
/// neighbor and says the board is unclaimed; then B learns the owner's claim, but a lag drops
/// its trust log, and only its Hello reaches us. Kept, B's old entry would count that Hello as
/// unclaimed, as in `a_members_auth_complete_goes_with_its_neighbor`. Forgotten on `Lagged`,
/// the joiner still waits. It asks again (`MeshMsg::AuthCompleteRequest`); B's answer, its
/// auth log, `AuthComplete` naming the owner, then its Hello, counts.
#[wasm_bindgen_test]
async fn a_lag_forgets_every_members_auth_complete() {
    let (host, member, other) = ([40; 32], [45; 32], [46; 32]);
    let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
    b.lane.caught_up.set(true);
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let mut auth_completes = AuthCompletes::default();
    for id in [member, other] {
        auth_completes.note(id, true, joined.lane.my_id, id, None);
        assert_eq!(CatchUpSource::of(id, true, Some(host), &auth_completes), Some(CatchUpSource::AuthComplete { founder: None }));
    }
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    for id in [member, other] {
        assert_eq!(CatchUpSource::of(id, true, Some(host), &auth_completes), None, "gone on Lagged");
    }
    assert!(auth_completes.request_due(0, joined.lane.claim_waits_for_catch_up()), "it asks for a fresh one");

    let owner = DeviceKey::generate();
    for entry in [owner.genesis(), owner.set_access(AccessMode::LinkEditor, 1, [7; 16])] {
        b.lane.clone().process(TrustAction::Receive(entry), None, None, Publish::None).await.unwrap();
    }
    let answer = auth_complete_answer_of(&b, member).await;
    let trust = answer.iter().position(|m| matches!(m, MeshMsg::Trust(_)));
    let complete = answer.iter().position(|m| matches!(m, MeshMsg::AuthComplete { id, founder } if *id == member && *founder == Some(owner.id())));
    let hello = answer.iter().position(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_) | MeshMsg::Sealed(_)));
    assert!(trust.is_some() && trust < complete && complete < hello, "auth log, AuthComplete, Hello: {trust:?} {complete:?} {hello:?}");
    let copy = |m: &MeshMsg| -> MeshMsg { postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap() };
    let only_hello = vec![copy(&answer[hello.unwrap()])];
    hear_from(&joined, member, host, only_hello, &mut auth_completes).await;
    assert!(!joined.lane.caught_up(), "B's Hello alone doesn't count after the lag");
    let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
    assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));

    hear_from(&joined, member, host, answer, &mut auth_completes).await;
    assert_eq!(joined.lane.founder(), Some(owner.id()), "B's trust log arrived");
    assert!(joined.lane.caught_up(), "a fresh AuthComplete after the gap counts");
    assert!(!joined.lane.claim_waits_for_catch_up());
    assert!(!auth_completes.request_due(u64::MAX, joined.lane.claim_waits_for_catch_up()), "it stops asking once caught up");
    assert!(!lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "a claimed board: no claim");

    let never_caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("stray"), true);
    assert!(auth_complete_answer_of(&never_caught_up, member).await.is_empty(), "a joiner that never caught up doesn't answer");
}

/// A link host that ever sent `AuthComplete` counts only by its current one, never as a host
/// from before `AuthComplete` (whose Hellos count whatever claim it knows): not once it left
/// and came back, nor after a lag. An older host counts as before, until we lose messages:
/// its auth log may be among them (review of #114).
#[wasm_bindgen_test]
fn a_link_host_counts_as_an_older_host_only_until_it_sends_auth_complete_or_we_lose_messages() {
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let host_endpoint = SecretKey::generate().public();
    let host = *host_endpoint.as_bytes();
    let owner = Some([50; 32]);

    let mut auth_completes = AuthCompletes::default();
    assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), Some(CatchUpSource::Host), "an older host, as before");
    auth_completes.note(host, true, joined.lane.my_id, host, owner);
    assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), Some(CatchUpSource::AuthComplete { founder: owner }));
    catch_up_on_event(&Event::NeighborDown(host_endpoint), &mut auth_completes, &joined.lane);
    assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "gone with its neighbor, and no older host");
    auth_completes.note(host, true, joined.lane.my_id, host, owner);
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "gone on Lagged, and no older host");

    let mut auth_completes = AuthCompletes::default();
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "an older host's auth log may be lost");
}

/// A lag also drops what the receive loop had already tagged as from a catch-up source: a
/// Hello still on its way through the lane, and the Hello a catch-up waits to confirm.
#[wasm_bindgen_test]
async fn a_lag_drops_hellos_tagged_before_it_and_the_one_waiting_to_confirm() {
    let (host, member) = ([40; 32], [47; 32]);
    let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
    b.lane.caught_up.set(true);
    let hello = neighbor_catchup_of(&b, member)
        .await
        .into_iter()
        .find(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_)))
        .expect("B sends a Hello");

    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let mut auth_completes = AuthCompletes::default();
    auth_completes.note(member, true, joined.lane.my_id, member, None);
    let (catch_up, losses) = (CatchUpSource::of(member, true, Some(host), &auth_completes), auth_completes.losses);
    assert!(catch_up.is_some());
    let result = joined.lane.clone().process(TrustAction::Refresh, Some(hello), Some(member), Publish::None).await;
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    let (mut ae, mut results) = (AntiEntropy::new(0, 1), LaneResults::default());
    let tag = LaneTag::Message { from: member, catch_up, losses };
    results.settle(&joined.lane, &mut ae, &mut auth_completes, 0, tag, result.map(|(_, hellos)| hellos).map_err(|_| ()));
    gloo_timers::future::TimeoutFuture::new(300).await;
    assert!(joined.lane.catch_up_hello.borrow().is_none(), "a Hello tagged before the lag isn't kept for catch-up");
    assert!(!joined.lane.caught_up());

    joined.lane.catch_up_hello.replace(Some(Rc::new(SyncMsg::Resync { path: "p".into() })));
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    assert!(joined.lane.catch_up_hello.borrow().is_none(), "the Hello waiting to confirm goes too");
}

/// After a loss, a waiting joiner asks its neighbors for a fresh `AuthComplete` every
/// `AUTH_COMPLETE_REQUEST_MS` until it stops waiting. One `AuthComplete` doesn't stop it: its
/// sender may leave before its Hello lands.
#[wasm_bindgen_test]
fn a_waiting_joiner_asks_for_auth_complete_after_a_loss_until_it_catches_up() {
    let interval = riftpipe_core::sync::AUTH_COMPLETE_REQUEST_MS;
    let mut auth_completes = AuthCompletes::default();
    assert!(!auth_completes.request_due(0, true), "no loss, no ask");
    auth_completes.lost();
    assert!(!auth_completes.request_due(1_000, false), "not waiting: no ask");
    assert!(auth_completes.request_due(1_000, true));
    assert!(!auth_completes.request_due(1_000 + interval - 1, true), "asked too recently");
    assert!(auth_completes.request_due(1_000 + interval, true), "nothing arrived: ask again");
    auth_completes.note([3; 32], true, [9; 32], [3; 32], None);
    assert!(auth_completes.request_due(1_000 + 2 * interval, true), "an AuthComplete alone doesn't stop the asking");
    auth_completes.forget([3; 32]);
    assert!(auth_completes.request_due(1_000 + 3 * interval, true), "its sender left before its Hello: still asking");
    assert!(!auth_completes.request_due(1_000 + 10 * interval, false), "caught up (or learned a claim): no more asks");
}

/// A link-holder neighbor that answers a waiting joiner's loss with a bogus `AuthComplete` (a
/// founder whose genesis never comes, or none and no Hello) doesn't silence it: the joiner keeps
/// asking, and an honest member's answer still ends the wait (review of #114).
#[wasm_bindgen_test]
async fn a_bogus_auth_complete_doesnt_stop_a_waiting_joiner_asking() {
    let interval = riftpipe_core::sync::AUTH_COMPLETE_REQUEST_MS;
    let (host, liar, member) = ([40; 32], [48; 32], [49; 32]);
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    let mut auth_completes = AuthCompletes::default();
    catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
    assert!(auth_completes.request_due(0, joined.lane.claim_waits_for_catch_up()));

    for (at, founder) in [(interval, Some([0xAA; 32])), (2 * interval, None)] {
        let bogus = MeshMsg::AuthComplete { id: liar, founder };
        hear_from(&joined, liar, host, vec![bogus], &mut auth_completes).await;
        assert!(joined.lane.claim_waits_for_catch_up(), "a bogus AuthComplete with no Hello ends no wait");
        assert!(auth_completes.request_due(at, joined.lane.claim_waits_for_catch_up()), "nor silences the asking");
    }

    let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
    b.lane.caught_up.set(true);
    hear_from(&joined, member, host, auth_complete_answer_of(&b, member).await, &mut auth_completes).await;
    assert!(joined.lane.caught_up(), "an honest member's answer ends the wait");
    assert!(!auth_completes.request_due(10 * interval, joined.lane.claim_waits_for_catch_up()), "and the asking");
}

/// A joined session says it holds the board's auth log only once it has caught up: then it
/// sends its auth log again and `AuthComplete` to the neighbors it already has. A session that
/// knows the board is claimed but lacks the genesis never says so (it would read as unclaimed).
#[wasm_bindgen_test]
async fn a_joined_session_says_it_holds_the_auth_log_once_caught_up() {
    let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
    assert!(!joined.lane.holds_full_auth_log());
    joined.lane.caught_up.set(true);
    joined.lane.announce_auth_complete();
    let sent = sent_messages(&joined);
    assert!(matches!(sent.last(), Some(MeshMsg::AuthComplete { id, founder: None }) if *id == [9; 32]), "{}", sent.len());

    let host = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("host"));
    assert!(host.lane.holds_full_auth_log(), "a host session holds it from the start");
    host.lane.au.borrow_mut().set_claimed_hint();
    let au = host.lane.au.borrow();
    assert!(!auth_catchup(&au, [9; 32], true).iter().any(|(_, m)| matches!(m, MeshMsg::AuthComplete { .. })));
}

#[wasm_bindgen_test]
async fn older_build_tab_disables_known_record_cache_while_new_build_keeps_it() {
    use js_sys::{Function, Promise};
    use wasm_bindgen::JsValue;
    use wasm_bindgen_futures::JsFuture;

    let topic = generate_secret();
    let key = DeviceKey::generate();
    let mut cache = Syncer::new(device_gossip_agent(&key));
    cache.local_text(CARD, OLD).unwrap();
    let rec = cache.durable(CARD).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &rec).await?;
        opfs::write_text_path_checked(&topic, CARD, OLD).await
    })
    .await
    .unwrap();

    // New-build Tab holding LateLease (shared riftpipe-v2 + exclusive riftpipe-late)
    // must keep KNOWN_RECORDS hits across publications.
    let mut tab = Tab::new(topic, key, cache);
    tab.hold_lease().await;
    assert!(!recovery::older_build_present(&topic).await);
    opfs::forget_known_records(&topic);

    let r0 = opfs::record_reads(&topic);
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert_eq!(opfs::record_reads(&topic), r0 + 1, "first publish reads OPFS");
    tab.drain();
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert_eq!(opfs::record_reads(&topic), r0 + 1, "second publish hits KNOWN_RECORDS");
    tab.drain();

    // An iframe waiting pending on riftpipe-late-<hex> without holding riftpipe-v2-<hex>
    // makes older_build_present == true and disables KNOWN_RECORDS.
    let late_name = recovery::late_lock_name(&topic);
    let spawn_pending = Function::new_with_args(
        "name",
        r#"
        const frame = document.createElement('iframe');
        document.body.append(frame);
        frame.contentWindow.eval(`name => {
            navigator.locks.request(name, () => new Promise(() => {})).catch(() => {});
        }`)(name);
        return frame;
    "#,
    );
    let frame = spawn_pending.call1(&JsValue::NULL, &late_name.into()).unwrap();
    for _ in 0..50 {
        if recovery::older_build_present(&topic).await {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(recovery::older_build_present(&topic).await);

    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert_eq!(
        opfs::record_reads(&topic),
        r0 + 2,
        "pending older-build tab must disable KNOWN_RECORDS and force OPFS read"
    );
    tab.drain();

    // Closing the older-build iframe restores KNOWN_RECORDS hits.
    let _ = Function::new_with_args("frame", "frame.remove()").call1(&JsValue::NULL, &frame);
    for _ in 0..50 {
        if !recovery::older_build_present(&topic).await {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(!recovery::older_build_present(&topic).await);

    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert_eq!(opfs::record_reads(&topic), r0 + 3, "re-populates KNOWN_RECORDS");
    tab.drain();
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert_eq!(opfs::record_reads(&topic), r0 + 3, "KNOWN_RECORDS hits restored");
    let _ = JsFuture::from(Promise::resolve(&JsValue::UNDEFINED)).await;
}

