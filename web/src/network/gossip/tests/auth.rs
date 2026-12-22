use super::{claim_and_grant, deliver, dup, hear, lww, soft_assert, soft_passkey};
use crate::network::gossip::auth::{Accepted, Auth};
use crate::network::gossip::loop_driver::neighbor_up_catchup;
use crate::network::gossip::store::{
    epoch_store_key, load_ask, load_epochs, local_storage, store_hex_postcard, trust_store_key,
    LEGACY_TRUST_STORE_KEY,
};
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role, TrustEntry};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::security::passkey::PasskeyAssertion;
use riftpipe_core::sync::outqueue::Scope;
use riftpipe_core::sync::{MeshMsg, SyncMsg};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen_test::*;

/// Offline: the claim is persisted per board — claiming (persisting) another
/// board doesn't overwrite it, so a reloaded owner's board stays locked
/// (sealed) even with nobody else online. The legacy board-unscoped log only
/// migrates into this browser's own hosted board.
#[wasm_bindgen_test]
fn claim_persists_per_board() {
    let topic_a = riftpipe_core::security::crypto::generate_secret();
    let topic_b = riftpipe_core::security::crypto::generate_secret();
    let mut a = Auth::load(DeviceKey::from_seed(&[31; 32]), BoardBinding::legacy(topic_a));
    a.lock_as_author().expect("A claims board A");
    let mut b = Auth::load(DeviceKey::from_seed(&[32; 32]), BoardBinding::legacy(topic_b));
    assert!(!b.locked(), "board A's claim doesn't leak onto board B");
    b.lock_as_author().expect("B claims board B");

    let a2 = Auth::load(DeviceKey::from_seed(&[31; 32]), BoardBinding::legacy(topic_a));
    assert!(a2.locked() && a2.is_author(), "board A is still claimed after board B persisted");
    assert!(a2.can_read() && a2.epochs().latest_held_seq() == Some(1), "A re-opens its epoch key");

    // Legacy log: left alone on a foreign board; on our own hosted board,
    // dropped if someone else founded it (it could lock us out of our own
    // board), migrated only if we did.
    let store = local_storage().expect("localStorage");
    let other_founder = vec![DeviceKey::from_seed(&[33; 32]).genesis()];
    store_hex_postcard(LEGACY_TRUST_STORE_KEY, &other_founder);
    let foreign = Auth::load(DeviceKey::from_seed(&[34; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    assert!(!foreign.locked(), "legacy log must not migrate into a board we don't host");
    assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_some(), "legacy log kept");

    let prior_secret = crate::security::secrets::get("riftpipe:board_secret");
    let own_secret = riftpipe_core::security::crypto::generate_secret();
    crate::sync::tree_sync::persist_board_secret(&riftpipe_core::security::crypto::BoardSecret::Legacy(own_secret));
    let own = Auth::load(DeviceKey::from_seed(&[34; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&own_secret)));
    assert!(!own.locked(), "another founder's legacy log must not lock the host out of its own board");
    assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_none(), "the foreign legacy log is dropped");

    let mine = vec![DeviceKey::from_seed(&[35; 32]).genesis()];
    store_hex_postcard(LEGACY_TRUST_STORE_KEY, &mine);
    let own_secret = riftpipe_core::security::crypto::generate_secret();
    crate::sync::tree_sync::persist_board_secret(&riftpipe_core::security::crypto::BoardSecret::Legacy(own_secret));
    let own = Auth::load(DeviceKey::from_seed(&[35; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&own_secret)));
    assert!(own.locked() && own.is_author(), "our own legacy claim migrates into our hosted board");
    assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_none(), "legacy key removed after migration");
    match prior_secret {
        Some(s) => crate::security::secrets::set("riftpipe:board_secret", &s),
        None => crate::security::secrets::remove("riftpipe:board_secret"),
    }
}

/// Offline: a board known claimed only from its OPFS marker (localStorage —
/// and so the trust log — lost) sends nothing in plaintext, accepts no
/// unsealed writes, and can't be re-claimed, until the real log arrives.
#[wasm_bindgen_test]
fn claimed_hint_holds_writes_until_the_trust_log_arrives() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut fresh = Auth::load(DeviceKey::from_seed(&[41; 32]), BoardBinding::legacy(topic));
    fresh.set_claimed_hint();
    assert!(fresh.locked() && !fresh.can_read(), "treated as claimed, no key yet");
    let lww = SyncMsg::Lww { path: "x".into(), version: 1, bytes: b"1".to_vec() };
    assert!(fresh.sign(lww).is_none(), "nothing goes out unsealed");
    let plain = MeshMsg::Sync(SyncMsg::Lww { path: "y".into(), version: 1, bytes: b"2".to_vec() });
    assert!(fresh.accept(plain).apply.is_empty(), "unsealed writes are dropped");
    assert!(fresh.lock_as_author().is_none(), "a known-claimed board can't be re-claimed");

    let mut owner = Auth::load(DeviceKey::from_seed(&[42; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    let acc = owner.lock_as_author().unwrap();
    assert!(owner.take_claim_to_mark(), "a fresh claim is marked once");
    assert!(!owner.take_claim_to_mark());
    deliver(&acc, &mut fresh);
    assert_eq!(fresh.trust().founder(), Some(owner.my_id()), "the real log takes over");
    assert!(!fresh.take_claim_to_mark(), "already marked (the hint came from the marker)");
}

/// A tab opened before a sibling tab claimed the board picks the claim (and
/// the epoch) up from the sibling's `storage` events and stops sending
/// plaintext at once.
#[wasm_bindgen_test]
fn sibling_tab_claim_arrives_via_storage() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut early = Auth::load(DeviceKey::from_seed(&[61; 32]), BoardBinding::legacy(topic));
    let lww = |p: &str| SyncMsg::Lww { path: p.into(), version: 1, bytes: b"1".to_vec() };
    assert!(matches!(early.sign(lww("a")), Some(MeshMsg::Sync(_))), "open board: plain Sync");

    let mut claimer = Auth::load(DeviceKey::from_seed(&[61; 32]), BoardBinding::legacy(topic));
    claimer.lock_as_author().unwrap();
    let store = local_storage().unwrap();
    let (tk, ek) = (trust_store_key(&topic), epoch_store_key(&topic));

    let acc = early.sync_from_storage(&tk, &store.get_item(&tk).unwrap().unwrap());
    assert!(early.locked() && early.is_author(), "the sibling's claim arrived");
    assert!(acc.send.is_empty(), "no duplicate epoch minted: the sibling's was taken first");
    assert_eq!(early.epochs().announces().len(), claimer.epochs().announces().len());
    assert!(matches!(early.sign(lww("b")), Some(MeshMsg::Sealed(_))), "sealed from now on");
    let again = early.sync_from_storage(&ek, &store.get_item(&ek).unwrap().unwrap());
    assert!(again.send.is_empty() && again.apply.is_empty(), "the epochs event is idempotent");
    assert!(early.sync_from_storage("riftpipe:unrelated", "00").send.is_empty());
}

/// Two tabs on one board persist through a read-union-write: neither tab's
/// write rolls back an entry or announce only the other has seen.
#[wasm_bindgen_test]
fn two_tabs_persist_the_union() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut tab1 = Auth::load(DeviceKey::from_seed(&[51; 32]), BoardBinding::legacy(topic));
    tab1.lock_as_author().unwrap();
    let mut tab2 = Auth::load(DeviceKey::from_seed(&[51; 32]), BoardBinding::legacy(topic));
    assert!(tab2.is_author(), "tab 2 loaded the claim");
    let (x, y) = ([52; 32], [53; 32]);
    tab1.make_grant(x).unwrap();
    tab2.make_grant(y).unwrap(); // tab 2 never saw the grant of x
    tab1.make_revoke(x).unwrap();
    tab2.make_grant([54; 32]).unwrap(); // must not roll the revoke back

    let reloaded = Auth::load(DeviceKey::from_seed(&[51; 32]), BoardBinding::legacy(topic));
    assert!(reloaded.trust().is_revoked(&x), "tab 1's revoke survived tab 2's later write");
    assert!(reloaded.trust().is_authorized(&y) && reloaded.trust().is_authorized(&[54; 32]));

    let stored = load_epochs(&topic);
    for a in tab1.epochs().announces().iter().chain(tab2.epochs().announces()) {
        assert!(stored.iter().any(|s| s.sig == a.sig), "every tab's announce is persisted");
    }
}

/// Offline: a claimed board seals content under an epoch key that only
/// approved devices hold, and removing a device rotates it out — it can't
/// open anything sealed afterwards while the remaining member still can.
/// On a claimed (restricted) board the NeighborUp auth catch-up goes
/// swarm-wide: nothing else repairs lost auth state.
#[wasm_bindgen_test]
fn neighbor_up_auth_catchup_is_swarm_wide_on_a_claimed_board() {
    let mut a = Auth::load(DeviceKey::from_seed(&[72; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    a.lock_as_author().expect("unclaimed board locks");
    let sy = riftpipe_core::sync::Syncer::new("nu");
    let batch = neighbor_up_catchup(&a, &sy, [7; 32], |_| false, false);
    let auth: Vec<Scope> = batch
        .iter()
        .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
        .map(|(s, _, _)| *s)
        .collect();
    assert!(auth.len() >= 2, "genesis + epoch 1: {auth:?}");
    assert!(auth.iter().all(|s| *s == Scope::Swarm), "{auth:?}");

    // A Viewer board too: a link-holder that missed it would never learn it's view-only.
    a.set_access(AccessMode::LinkViewer).expect("the owner opens it up");
    let batch = neighbor_up_catchup(&a, &sy, [7; 32], |_| false, false);
    let auth: Vec<Scope> = batch
        .iter()
        .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
        .map(|(s, _, _)| *s)
        .collect();
    assert!(auth.len() >= 3, "genesis + access + epoch 1: {auth:?}");
    assert!(auth.iter().all(|s| *s == Scope::Swarm), "viewer: {auth:?}");
}


/// A stray claim splits a third device that hears it first (tk_b5b0eccc). Owner A claims
/// the board; B, a link-holder that hasn't heard A's claim yet, claims it too (a Claim
/// click before catch-up). A board has one genesis and the first one a device applies wins,
/// so C, hearing B's claim before A's, follows B for good: A's approval of C, A's epoch and
/// A's content never land there, and a reload keeps B. D, hearing A's claim first, is on
/// A's board.
#[wasm_bindgen_test]
async fn a_stray_claim_heard_first_splits_a_third_device() {
    use riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[111; 32]), BoardBinding::legacy(generate_secret()));
    let mut b = Auth::load(DeviceKey::from_seed(&[112; 32]), BoardBinding::legacy(generate_secret()));
    let a_claim = a.lock_as_author().expect("A claims");
    let b_claim = b.lock_as_author().expect("B claims before it has heard A's claim");
    deliver(&b_claim, &mut a);
    deliver(&a_claim, &mut b);
    assert_eq!(a.trust().founder(), Some(a.my_id()), "A ignores B's genesis");
    assert_eq!(b.trust().founder(), Some(b.my_id()), "B ignores A's: it forked itself off");

    let session = Rc::new(());
    let (c_seed, c_binding) = ([113; 32], BoardBinding::legacy(generate_secret()));
    let c = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&c_seed), c_binding, false).await.unwrap()));
    hear(c_binding, &c, &session, &b_claim).await;
    hear(c_binding, &c, &session, &a_claim).await;
    assert_eq!(c.borrow().trust().founder(), Some(b.my_id()), "C follows the claim it heard first: B's");

    let ask = c.borrow_mut().request_access("").expect("C asks to edit");
    a.accept(dup(&ask));
    let c_id = c.borrow().my_id();
    let approved = a.make_grant(c_id).expect("the owner approves C");
    hear(c_binding, &c, &session, &approved).await;
    assert!(!c.borrow().authorized() && !c.borrow().can_read(), "A isn't an Admin on C: its grant and wrap don't apply");
    let owners_write = a.sign(lww("owner")).expect("A writes");
    assert!(c.borrow_mut().accept(owners_write).apply.is_empty(), "A's content never opens on C");
    let reloaded = Auth::load_authoritative(DeviceKey::from_seed(&c_seed), c_binding, true).await.unwrap();
    assert_eq!(reloaded.trust().founder(), Some(b.my_id()), "a reload keeps the split");

    b.accept(ask);
    let strays = b.make_grant(c_id).expect("the stray claimer approves C");
    hear(c_binding, &c, &session, &strays).await;
    assert!(c.borrow().authorized() && c.borrow().can_read(), "C is a member of B's fork");

    let (d_seed, d_binding) = ([114; 32], BoardBinding::legacy(generate_secret()));
    let d = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&d_seed), d_binding, false).await.unwrap()));
    hear(d_binding, &d, &session, &a_claim).await;
    hear(d_binding, &d, &session, &b_claim).await;
    assert_eq!(d.borrow().trust().founder(), Some(a.my_id()), "D heard A's claim first and stays on A's board");
    a.accept(d.borrow_mut().request_access("").expect("D asks to edit"));
    let d_id = d.borrow().my_id();
    hear(d_binding, &d, &session, &a.make_grant(d_id).expect("the owner approves D")).await;
    let owners_write = a.sign(lww("owner")).expect("A writes");
    assert_eq!(d.borrow_mut().accept(owners_write).apply.len(), 1, "A's content opens on D");
}

/// Anyone-with-link Viewer: a link-holder reads the owner's unsealed signed
/// writes; it sends nothing but read requests, which the owner answers without
/// applying; forged and unsigned writes are dropped.
#[wasm_bindgen_test]
fn viewer_board_reads_unsealed_and_gates_writes() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[91; 32]), BoardBinding::legacy(topic()));
    let mut b = Auth::load(DeviceKey::from_seed(&[92; 32]), BoardBinding::legacy(topic()));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    deliver(&claim, &mut b);
    let r = a.set_access(AccessMode::LinkViewer).expect("the owner moves the dial");
    assert!(matches!(r.send[0], MeshMsg::Trust(TrustEntry::Access { .. })));
    assert!(r.send_full_state, "the owner's tree goes out in the new format");
    deliver(&r, &mut b);
    assert_eq!(b.mode(), AccessMode::LinkViewer);
    assert!(b.can_read() && b.view_only() && !b.can_write());

    let w = a.sign(lww("a")).expect("the owner writes");
    assert!(matches!(w, MeshMsg::SignedSync(_)), "viewer content is not epoch-sealed");
    assert_eq!(b.accept(dup(&w)).apply.len(), 1, "a link-holder reads it");

    assert!(b.sign(lww("b")).is_none(), "a view-only device sends no write");
    let hello = b.sign(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).expect("a read request goes out");
    let got = a.accept(hello);
    assert!(got.apply.is_empty() && got.read_only.len() == 1, "answered, never applied");

    let forged = MeshMsg::SignedSync(DeviceKey::from_seed(&[92; 32]).sign_write(postcard::to_allocvec(&lww("f")).unwrap()));
    assert!(a.accept(forged).apply.is_empty(), "a non-member's signed write is dropped");
    assert!(a.accept(MeshMsg::Sync(lww("p"))).apply.is_empty(), "an unsigned write is dropped");
}

#[wasm_bindgen_test]
fn viewer_board_rejects_state_digest_and_resync_request() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let t = topic();
    let mut a = Auth::load(DeviceKey::from_seed(&[191; 32]), BoardBinding::legacy(t));
    let mut b = Auth::load(DeviceKey::from_seed(&[192; 32]), BoardBinding::legacy(t));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    deliver(&claim, &mut b);
    let r = a.set_access(AccessMode::LinkViewer).expect("owner switches to LinkViewer");
    deliver(&r, &mut b);
    assert!(b.view_only());

    // View-only peer cannot sign StateDigest or ResyncRequest.
    let digest = [0x5A; 32];
    assert!(b.sign(SyncMsg::StateDigest { digest }).is_none(), "view_only peer must not sign StateDigest");
    assert!(b.sign(SyncMsg::ResyncRequest).is_none(), "view_only peer must not sign ResyncRequest");

    // Authorized member rejects forged signed and unsigned StateDigest / ResyncRequest from viewer.
    let b_key = DeviceKey::from_seed(&[192; 32]);
    let forged_digest = MeshMsg::SignedSync(
        b_key.sign_write(postcard::to_allocvec(&SyncMsg::StateDigest { digest }).unwrap()),
    );
    let forged_req = MeshMsg::SignedSync(b_key.sign_write(postcard::to_allocvec(&SyncMsg::ResyncRequest).unwrap()));
    for msg in [
        forged_digest,
        forged_req,
        MeshMsg::Sync(SyncMsg::StateDigest { digest }),
        MeshMsg::Sync(SyncMsg::ResyncRequest),
    ] {
        let acc = a.accept(msg);
        assert!(acc.apply.is_empty(), "unauthorized resync msg must not apply");
        assert!(acc.read_only.is_empty(), "unauthorized resync msg must not enter read_only");
    }
}

#[wasm_bindgen_test]
fn viewer_board_allows_image_strat_advert_and_converges_hello_first() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let t = topic();
    let mut a = Auth::load(DeviceKey::from_seed(&[193; 32]), BoardBinding::legacy(t));
    let mut b = Auth::load(DeviceKey::from_seed(&[194; 32]), BoardBinding::legacy(t));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    deliver(&claim, &mut b);
    let r = a.set_access(AccessMode::LinkViewer).expect("owner switches to LinkViewer");
    deliver(&r, &mut b);
    assert!(b.view_only());

    // View-only peer may sign image StratAdvert, but not non-image StratAdvert or StratDelta.
    assert!(b.sign(SyncMsg::StratAdvert { path: "x.md".into(), sv: vec![], reply: true }).is_none());
    assert!(b.sign(SyncMsg::StratDelta { path: "att/pic.png".into(), bytes: vec![1, 2] }).is_none());

    let mut member_sy = riftpipe_core::sync::Syncer::new("member");
    let mut viewer_sy = riftpipe_core::sync::Syncer::new("viewer");
    let png = riftpipe_core::file_types::binary::image::encode_rgba(
        64,
        64,
        &[200, 50, 100, 255].repeat(64 * 64),
    );
    member_sy.local_image("att/pic.png", &png).expect("member seeds image");

    // 1. Viewer sends Hello -> member admits as read_only -> replies with StratAdvert(DigestFrom).
    let hello = b.sign(viewer_sy.hello()).expect("viewer signs Hello");
    let acc = a.accept(hello);
    assert!(acc.apply.is_empty() && acc.read_only.len() == 1);
    let digest_adverts: Vec<MeshMsg> = acc
        .read_only
        .into_iter()
        .flat_map(|m| member_sy.receive_untrusted_read(m).replies)
        .filter_map(|r| a.sign(r))
        .collect();
    assert!(!digest_adverts.is_empty());

    // 2. Viewer applies member's StratAdvert(DigestFrom) -> signs StratAdvert(GridTo).
    let viewer_replies: Vec<SyncMsg> = digest_adverts
        .into_iter()
        .flat_map(|m| b.accept(m).apply)
        .flat_map(|m| viewer_sy.receive(m).replies)
        .collect();
    let grid_adverts: Vec<MeshMsg> = viewer_replies
        .into_iter()
        .filter_map(|r| b.sign(r))
        .collect();
    assert!(!grid_adverts.is_empty(), "viewer must sign image StratAdvert(GridTo)");

    // 3. Member admits viewer's StratAdvert(GridTo) into read_only (never apply) -> replies with StratDelta.
    let member_replies: Vec<SyncMsg> = grid_adverts
        .into_iter()
        .flat_map(|m| {
            let acc = a.accept(m);
            assert!(acc.apply.is_empty(), "viewer StratAdvert must never apply as write");
            acc.read_only
        })
        .flat_map(|m| member_sy.receive_untrusted_read(m).replies)
        .collect();
    let deltas: Vec<MeshMsg> = member_replies
        .into_iter()
        .filter_map(|r| a.sign(r))
        .collect();
    assert!(!deltas.is_empty(), "member must reply with StratDelta");

    // 4. Viewer applies StratDelta -> reconstructs full PNG.
    let mut got = None;
    for m in deltas {
        for sync_msg in b.accept(m).apply {
            if let Some(riftpipe_core::sync::Change::Write { path, bytes }) = viewer_sy.receive(sync_msg).change {
                if path == "att/pic.png" {
                    got = Some(bytes);
                }
            }
        }
    }
    assert_eq!(got.as_deref(), Some(png.as_slice()));
}

/// Viewer → Restricted rotates the epoch: the member keeps reading, the
/// link-holder (never wrapped) is blind again.
#[wasm_bindgen_test]
fn switch_to_restricted_rotates_and_blinds_link_holders() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[93; 32]), BoardBinding::legacy(topic()));
    let mut m = Auth::load(DeviceKey::from_seed(&[94; 32]), BoardBinding::legacy(topic()));
    let mut b = Auth::load(DeviceKey::from_seed(&[95; 32]), BoardBinding::legacy(topic()));
    claim_and_grant(&mut a, &mut m, &mut [&mut b]);
    let v = a.set_access(AccessMode::LinkViewer).unwrap();
    deliver(&v, &mut b);
    deliver(&v, &mut m);
    assert!(b.can_read(), "viewer: the link-holder reads");
    let before = a.epochs().latest_held_seq().unwrap();

    let r = a.set_access(AccessMode::Restricted).expect("back to restricted");
    assert!(r.send.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "entering restricted rotates");
    assert_eq!(a.epochs().latest_held_seq(), Some(before + 1));
    deliver(&r, &mut b);
    deliver(&r, &mut m);
    assert!(!b.can_read() && m.can_read());
    let s = a.sign(lww("after")).unwrap();
    assert!(matches!(s, MeshMsg::Sealed(_)));
    assert!(b.accept(dup(&s)).apply.is_empty(), "the link-holder can't open it");
    assert_eq!(m.accept(s).apply.len(), 1, "the member can");
}

/// Only an Admin of a claimed board moves the dial, and a no-op is refused.
#[wasm_bindgen_test]
fn set_access_is_admin_only_and_skips_no_ops() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut fresh = Auth::load(DeviceKey::from_seed(&[96; 32]), BoardBinding::legacy(topic()));
    assert!(fresh.set_access(AccessMode::LinkViewer).is_none(), "an unclaimed board has no dial");
    let mut a = Auth::load(DeviceKey::from_seed(&[97; 32]), BoardBinding::legacy(topic()));
    let mut m = Auth::load(DeviceKey::from_seed(&[98; 32]), BoardBinding::legacy(topic()));
    claim_and_grant(&mut a, &mut m, &mut []);
    assert!(a.set_access(AccessMode::Restricted).is_none(), "already restricted");
    assert!(m.set_access(AccessMode::LinkViewer).is_none(), "a Member can't move the dial");
}

/// Content a member sealed while the board was Restricted still lands after
/// the owner opens it up.
#[wasm_bindgen_test]
fn members_still_open_sealed_content_after_opening_up() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[99; 32]), BoardBinding::legacy(topic()));
    let mut m = Auth::load(DeviceKey::from_seed(&[100; 32]), BoardBinding::legacy(topic()));
    claim_and_grant(&mut a, &mut m, &mut []);
    let sealed = m.sign(lww("pre")).unwrap();
    assert!(matches!(sealed, MeshMsg::Sealed(_)));
    a.set_access(AccessMode::LinkViewer).unwrap();
    assert_eq!(a.accept(sealed).apply.len(), 1);
}

/// A member that missed the switch to Restricted (it got the rotation, not the
/// `Access` entry) still writes unsealed: the owner drops it and re-sends the
/// setting, once per signer per window; the member then seals.
#[wasm_bindgen_test]
fn a_member_that_missed_the_switch_to_restricted_is_sent_the_access_entry() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[102; 32]), BoardBinding::legacy(topic()));
    let mut m = Auth::load(DeviceKey::from_seed(&[103; 32]), BoardBinding::legacy(topic()));
    claim_and_grant(&mut a, &mut m, &mut []);
    deliver(&a.set_access(AccessMode::LinkViewer).unwrap(), &mut m);
    let r = a.set_access(AccessMode::Restricted).unwrap();
    for msg in r.send.iter().filter(|x| matches!(x, MeshMsg::Epoch(_))) {
        m.accept(dup(msg)); // the Trust(Access) frame is lost
    }
    assert_eq!(m.mode(), AccessMode::LinkViewer);
    let leak = m.sign(lww("leak")).unwrap();
    assert!(matches!(leak, MeshMsg::SignedSync(_)), "it still writes unsealed");
    let got = a.accept(dup(&leak));
    assert!(got.apply.is_empty(), "the owner drops the unsealed write");
    assert!(got.send.iter().any(|x| matches!(x, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::Restricted, .. }))));
    assert!(a.accept(leak).send.is_empty(), "rate-limited per signer");
    deliver(&got, &mut m);
    assert_eq!(m.mode(), AccessMode::Restricted);
    assert!(matches!(m.sign(lww("ok")), Some(MeshMsg::Sealed(_))));
}

/// An `Access` entry whose signer isn't an Admin waits in the log's buffer: it is
/// neither re-sent in the catch-up nor persisted.
#[wasm_bindgen_test]
fn waiting_access_entries_are_not_resent() {
    let mut a = Auth::load(DeviceKey::from_seed(&[104; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    a.lock_as_author().unwrap();
    a.add_trust(DeviceKey::from_seed(&[105; 32]).set_access(AccessMode::LinkEditor, 1, [1; 16]));
    assert_eq!(a.mode(), AccessMode::Restricted);
    assert!(!a.catchup().iter().any(|x| matches!(x, MeshMsg::Trust(TrustEntry::Access { .. }))));
    let reloaded = Auth::load(DeviceKey::from_seed(&[104; 32]), BoardBinding::legacy(a.topic()));
    assert!(!reloaded.entries().iter().any(|x| matches!(x, TrustEntry::Access { .. })), "not persisted");
}

/// A sibling tab's dial change arrives through its `storage` event: this tab
/// switches mode and re-sends its state in the new format.
#[wasm_bindgen_test]
fn sibling_tab_access_change_arrives_via_storage() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut tab1 = Auth::load(DeviceKey::from_seed(&[101; 32]), BoardBinding::legacy(topic));
    tab1.lock_as_author().unwrap();
    let mut tab2 = Auth::load(DeviceKey::from_seed(&[101; 32]), BoardBinding::legacy(topic));
    assert_eq!(tab2.mode(), AccessMode::Restricted);
    tab1.set_access(AccessMode::LinkViewer).unwrap();
    let tk = trust_store_key(&topic);
    let acc = tab2.sync_from_storage(&tk, &local_storage().unwrap().get_item(&tk).unwrap().unwrap());
    assert_eq!(tab2.mode(), AccessMode::LinkViewer);
    assert!(acc.send_full_state, "the dial moved: full state in the new format");
}

/// A browser's access request carries its (cleaned) display name, and the owner's
/// inbox lists the same name and safety code the requester holds; a re-signed
/// request replaces the older one, and a non-canonical name is dropped.
#[wasm_bindgen_test]
fn a_named_request_reaches_the_inbox_with_the_requesters_safety_code() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[106; 32]), BoardBinding::legacy(topic()));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    let mut b = Auth::load(DeviceKey::from_seed(&[107; 32]), BoardBinding::legacy(topic()));
    deliver(&claim, &mut b);
    assert!(b.locked() && !b.authorized());

    a.accept(b.request_access("  Chrome on macOS\u{202E} ").expect("b asks"));
    let mine = b.my_request().cloned().expect("b remembers its request");
    assert_eq!(mine.name, "Chrome on macOS?", "signed with the cleaned name");
    assert_eq!(a.pending().len(), 1);
    assert_eq!((a.pending()[0].name.as_str(), a.pending()[0].safety_code()), (mine.name.as_str(), mine.safety_code()));

    a.accept(b.request_access("Bob's laptop").expect("b asks again"));
    assert_eq!(a.pending().len(), 1, "one entry per device");
    assert_eq!(a.pending()[0].safety_code(), b.my_request().unwrap().safety_code(), "the newer request wins");

    let c = DeviceKey::from_seed(&[108; 32]);
    a.accept(MeshMsg::Request(JoinRequest::create(&c, "Carol ")));
    assert!(!a.pending().iter().any(|r| r.device_id == c.id()), "a non-canonical name is dropped");
}

/// The owner was away when b asked (the ask reached nobody), then came back (a
/// reload): the catch-up it floods makes b ask again at once — once per
/// catch-up — so the owner's inbox shows b with b's safety code, and the grant
/// lets b in. On a Restricted board and a Viewer board (riftboard's "Ask to edit" on both).
fn an_ask_made_while_the_owner_was_away_reaches_it_when_it_comes_back(mode: AccessMode, seeds: (u8, u8)) {
    let (topic_a, topic_b) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
    let mut a = Auth::load(DeviceKey::from_seed(&[seeds.0; 32]), BoardBinding::legacy(topic_a));
    let mut b = Auth::load(DeviceKey::from_seed(&[seeds.1; 32]), BoardBinding::legacy(topic_b));
    deliver(&a.lock_as_author().expect("unclaimed board locks"), &mut b);
    if mode != AccessMode::Restricted {
        deliver(&a.set_access(mode).expect("owner moves the dial"), &mut b);
    }
    assert_eq!(b.mode(), mode);
    let _lost = b.request_access("Bob").expect("b asks while the owner is away");
    let safety = b.my_request().unwrap().safety_code();

    let mut a = Auth::load(DeviceKey::from_seed(&[seeds.0; 32]), BoardBinding::legacy(topic_a));
    assert!(a.is_author() && a.pending().is_empty(), "the reloaded owner has heard no ask");
    b.ask_schedule_mut().on_sent(0); // the ask went out long before the owner came back
    let mut asks = 0;
    for m in a.catchup() {
        for s in b.accept(m).send {
            asks += usize::from(matches!(s, MeshMsg::Request(_)));
            a.accept(s);
        }
    }
    assert_eq!(asks, 1, "one ask per owner catch-up, however many messages it is");
    assert_eq!(a.pending().len(), 1, "the owner's inbox shows b");
    assert_eq!((a.pending()[0].name.as_str(), a.pending()[0].safety_code()), ("Bob", safety));

    deliver(&a.make_grant(b.my_id()).expect("owner approves b"), &mut b);
    assert!(b.authorized() && b.can_read() && b.can_write(), "b is in");
    assert!(b.my_request().is_none() && b.pending_ask().is_none(), "nothing left to ask");
    assert!(load_ask(&topic_b).is_none(), "the persisted ask is dropped once granted");
}

#[wasm_bindgen_test]
fn an_ask_to_join_made_while_the_owner_was_away_reaches_it_when_it_comes_back() {
    an_ask_made_while_the_owner_was_away_reaches_it_when_it_comes_back(AccessMode::Restricted, (121, 122));
}

#[wasm_bindgen_test]
fn an_ask_to_edit_made_while_the_owner_was_away_reaches_it_when_it_comes_back() {
    an_ask_made_while_the_owner_was_away_reaches_it_when_it_comes_back(AccessMode::LinkViewer, (123, 124));
}

/// A pending ask is re-announced on a backed-off clock (5 s, 15 s, 60 s, …) and
/// survives the requester's reload: still waiting, same safety code. The owner
/// keeps one inbox entry however often it hears it.
#[wasm_bindgen_test]
fn a_pending_ask_repeats_and_survives_a_reload() {
    let (topic_a, topic_b) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
    let mut a = Auth::load(DeviceKey::from_seed(&[125; 32]), BoardBinding::legacy(topic_a));
    let mut b = Auth::load(DeviceKey::from_seed(&[126; 32]), BoardBinding::legacy(topic_b));
    deliver(&a.lock_as_author().expect("unclaimed board locks"), &mut b);
    assert!(b.ask_due(u64::MAX).is_none(), "nothing asked, nothing repeated");
    a.accept(b.request_access("Bob").expect("b asks"));
    let safety = b.my_request().unwrap().safety_code();

    let now = js_sys::Date::now() as u64;
    assert!(b.ask_due(now).is_none(), "just asked");
    let again = b.ask_due(now + 5_000).expect("asks again after 5 s");
    assert!(matches!(&again, MeshMsg::Request(r) if r.safety_code() == safety), "the same ask");
    a.accept(again);
    assert!(b.ask_due(now + 5_000 + 14_999).is_none());
    a.accept(b.ask_due(now + 20_000).expect("then 15 s later"));
    assert_eq!(a.pending().len(), 1, "one inbox entry however often b asks");

    let mut b = Auth::load(DeviceKey::from_seed(&[126; 32]), BoardBinding::legacy(topic_b));
    assert!(b.locked() && !b.authorized());
    let mine = b.my_request().expect("the reloaded requester is still waiting");
    assert_eq!(mine.safety_code(), safety, "same safety code after the reload");
    assert!(b.ask_due(js_sys::Date::now() as u64 + 5_000).is_some(), "and keeps asking");
    let elsewhere = Auth::load(DeviceKey::from_seed(&[126; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    assert!(elsewhere.my_request().is_none(), "an ask is per board");

    deliver(&a.make_grant(b.my_id()).expect("owner approves b"), &mut b);
    assert!(b.authorized() && b.my_request().is_none());
    let mut b = Auth::load(DeviceKey::from_seed(&[126; 32]), BoardBinding::legacy(topic_b));
    assert!(b.my_request().is_none() && b.ask_due(u64::MAX).is_none(), "granted: no ask after a reload");
}

/// A wrapped member whose auth catch-up got lost keeps asking: the owner
/// re-sends its trust log + the current epoch, once per `AUTH_RESEND_MIN_MS`.
#[wasm_bindgen_test]
fn a_wrapped_members_repeated_request_draws_the_auth_state_again() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[73; 32]), BoardBinding::legacy(topic()));
    a.lock_as_author().expect("unclaimed board locks");
    let mut b = Auth::load(DeviceKey::from_seed(&[74; 32]), BoardBinding::legacy(topic()));
    a.accept(MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(&[74; 32]), String::new())));
    a.make_grant(b.my_id()).expect("owner grants b");
    assert_eq!(b.epochs().latest_held_seq(), None, "b never got the grant nor the wrap");

    let ask = || MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(&[74; 32]), String::new()));
    let again = a.accept(ask());
    assert!(again.send.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "trust log re-sent");
    assert!(again.send.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "current epoch re-sent");
    deliver(&again, &mut b);
    assert!(b.locked() && b.can_read(), "b knows the board is claimed and reads again");
    assert_eq!(b.epochs().latest_held_seq(), Some(1));
    assert!(a.accept(ask()).send.is_empty(), "rate-limited: nothing within the window");
}

#[wasm_bindgen_test]
fn claimed_board_seals_and_revoke_rotates() {
    // The three devices share one page's localStorage: give each its own
    // (random) topic so none starts from another's persisted claim/epochs —
    // everything b and c know must arrive over the "wire" below.
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[11; 32]), BoardBinding::legacy(topic()));
    let acc = a.lock_as_author().expect("unclaimed board locks");
    assert_eq!(a.epochs().latest_held_seq(), Some(1), "claiming mints epoch 1");

    let mut b = Auth::load(DeviceKey::from_seed(&[12; 32]), BoardBinding::legacy(topic()));
    let mut c = Auth::load(DeviceKey::from_seed(&[13; 32]), BoardBinding::legacy(topic()));
    let (b_id, c_id) = (b.my_id(), c.my_id());
    assert!(!b.locked() && !c.locked(), "b and c start fresh");
    deliver(&acc, &mut b);
    deliver(&acc, &mut c);
    assert!(b.locked() && !b.can_read(), "an un-approved device can't read a claimed board");
    assert_eq!(b.epochs().latest_known_seq(), Some(1), "b learned epoch 1 from the wire");
    let early = a.sign(SyncMsg::Lww { path: "early".into(), version: 1, bytes: b"0".to_vec() }).expect("owner seals");
    assert!(b.accept(dup(&early)).apply.is_empty(), "un-approved b can't open sealed content");

    a.accept(b.request_access("").expect("b asks"));
    a.accept(c.request_access("").expect("c asks"));
    let gb = a.make_grant(b_id).expect("owner grants b");
    deliver(&gb, &mut b);
    deliver(&gb, &mut c);
    let gc = a.make_grant(c_id).expect("owner grants c");
    deliver(&gc, &mut b);
    deliver(&gc, &mut c);
    assert!(b.can_read() && c.can_read(), "approved devices are wrapped into the epoch");

    let lww = |path: &str, bytes: &[u8]| SyncMsg::Lww { path: path.into(), version: 1, bytes: bytes.to_vec() };
    let s = a.sign(lww("x", b"1")).expect("owner seals");
    assert!(matches!(s, MeshMsg::Sealed(_)), "claimed-board content is sealed");
    assert_eq!(b.accept(dup(&s)).apply.len(), 1, "a member opens sealed content");

    let r = a.make_revoke(c_id).expect("owner removes c");
    assert!(matches!(r.send[0], MeshMsg::Trust(_)) && r.send.len() == 2, "revoke, then the new epoch");
    b.accept(dup(&r.send[0]));
    assert!(b.sign(lww("gap", b"g")).is_none(), "b saw the revoke, not the rotation: its write is held");
    let rotated = b.accept(dup(&r.send[1]));
    assert!(rotated.send_full_state, "the new epoch releases b's held writes (full state)");
    deliver(&r, &mut c);
    assert!(!c.can_read(), "the removed device lost read");
    assert!(b.can_read(), "the remaining member still reads");
    assert_eq!(a.epochs().latest_held_seq(), Some(2), "removal rotated the epoch");

    let s2 = a.sign(lww("y", b"2")).expect("owner seals under the new epoch");
    assert_eq!(b.accept(dup(&s2)).apply.len(), 1, "remaining member opens new content");
    assert!(c.accept(dup(&s2)).apply.is_empty(), "removed device can't open new content");
}

/// Offline: a delete is content — on a claimed board an approved device's
/// `Delete` is sealed and lands; an ungranted device can't seal one, an unsealed
/// signed one is dropped, and a removed device's (sealed under the old epoch)
/// never lands.
#[wasm_bindgen_test]
fn claimed_board_gates_deletes() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[81; 32]), BoardBinding::legacy(topic()));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    let mut b = Auth::load(DeviceKey::from_seed(&[82; 32]), BoardBinding::legacy(topic()));
    let mut c = Auth::load(DeviceKey::from_seed(&[83; 32]), BoardBinding::legacy(topic()));
    let mut d = Auth::load(DeviceKey::from_seed(&[84; 32]), BoardBinding::legacy(topic()));
    for to in [&mut b, &mut c, &mut d] {
        deliver(&claim, to);
    }
    a.accept(b.request_access("").expect("b asks"));
    a.accept(c.request_access("").expect("c asks"));
    let (b_id, c_id) = (b.my_id(), c.my_id());
    for g in [a.make_grant(b_id).expect("grant b"), a.make_grant(c_id).expect("grant c")] {
        deliver(&g, &mut b);
        deliver(&g, &mut c);
    }
    assert!(b.can_read() && c.can_read() && !d.can_read());

    let del = || SyncMsg::Delete { path: "x".into(), ids: vec![1], seen: vec![], origin: None, vv: vec![], version: 1 };
    let s = b.sign(del()).expect("an approved device seals its delete");
    assert!(matches!(s, MeshMsg::Sealed(_)), "a claimed-board delete is sealed");
    assert!(matches!(a.accept(dup(&s)).apply.as_slice(), [SyncMsg::Delete { .. }]), "an approved device's delete lands");
    assert!(d.sign(del()).is_none(), "an ungranted device can't seal a delete");
    let unsealed = MeshMsg::SignedSync(b.identity().sign_write(postcard::to_allocvec(&del()).unwrap()));
    assert!(a.accept(unsealed).apply.is_empty(), "an unsealed delete on a claimed board is dropped");

    let _ = a.make_revoke(c_id).expect("owner removes c"); // not delivered to c
    let s = c.sign(del()).expect("c still seals under epoch 1");
    assert!(a.accept(dup(&s)).apply.is_empty(), "a removed device's delete never lands");
}

/// A hold that lifts without a new key — the revoked device is re-granted
/// before the rotation reaches us — still sends the held writes.
#[wasm_bindgen_test]
fn regrant_lifts_the_hold_and_resends() {
    let topic = riftpipe_core::security::crypto::generate_secret;
    let mut a = Auth::load(DeviceKey::from_seed(&[71; 32]), BoardBinding::legacy(topic()));
    let claim = a.lock_as_author().unwrap();
    let mut b = Auth::load(DeviceKey::from_seed(&[72; 32]), BoardBinding::legacy(topic()));
    let mut c = Auth::load(DeviceKey::from_seed(&[73; 32]), BoardBinding::legacy(topic()));
    deliver(&claim, &mut b);
    deliver(&claim, &mut c);
    a.accept(b.request_access("").unwrap());
    a.accept(c.request_access("").unwrap());
    let (b_id, c_id) = (b.my_id(), c.my_id());
    for g in [a.make_grant(b_id).unwrap(), a.make_grant(c_id).unwrap()] {
        deliver(&g, &mut b);
    }
    assert!(!b.writes_held(), "b holds the current epoch");

    let revoke = a.make_revoke(c_id).unwrap();
    b.accept(dup(&revoke.send[0])); // the revoke, not (yet) the rotation
    assert!(b.writes_held(), "epoch 1 still wraps revoked c: held");
    let regrant = a.make_grant(c_id).unwrap();
    let lifted = b.accept(dup(&regrant.send[0]));
    assert!(!b.writes_held(), "c is no longer revoked: epoch 1 is sealable again");
    assert!(lifted.send_full_state, "the hold lifted without a new key: resend the held writes");
}

/// Offline: the owner claims with a passkey; a second device of the same person
/// links by assertion (no approve click), becomes an Admin, and is wrapped into the
/// epoch from its read request. A wrong passkey can't link; a third peer verifies
/// the link offline and isn't authorized by it.
#[wasm_bindgen_test]
fn passkey_claim_then_link_a_second_device() {
    // One board (one topic) for all three devices: load them before anything is
    // persisted, so none starts from another's stored log.
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut a = Auth::load(DeviceKey::from_seed(&[81; 32]), BoardBinding::legacy(topic));
    let mut b = Auth::load(DeviceKey::from_seed(&[82; 32]), BoardBinding::legacy(topic));
    let mut c = Auth::load(DeviceKey::from_seed(&[83; 32]), BoardBinding::legacy(topic));
    let (sk, cred) = soft_passkey(1, "localhost");
    let (ok, claim) = a.claim_with_passkey(cred.clone());
    assert!(ok && a.is_author(), "claimed and registered");
    assert_eq!(a.passkeys_for("localhost"), vec![cred.clone()]);
    assert!(a.passkeys_for("earv1.github.io").is_empty(), "a credential only asserts on its own RP id");
    let early = a.sign(SyncMsg::Lww { path: "early".into(), version: 1, bytes: b"0".to_vec() }).unwrap();

    deliver(&claim, &mut b);
    assert!(b.locked() && !b.authorized());
    let (no, none) = b.claim_with_passkey(soft_passkey(3, "localhost").1);
    assert!(!no && none.send.is_empty(), "a non-admin can't register a passkey");
    assert!(b.passkey_link_ask("other.example").is_none());
    let (challenge, nonce, creds) = b.passkey_link_ask("localhost").expect("a passkey to link with");
    assert_eq!(creds, vec![cred.clone()]);

    let (other_sk, _) = soft_passkey(2, "localhost");
    assert!(b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&other_sk, "localhost", &challenge)).is_none());
    assert!(!b.authorized(), "a different passkey can't link");

    let link = b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
    assert!(b.authorized() && b.is_admin(), "a passkey-linked device is an Admin");
    assert!(matches!(link.send[0], MeshMsg::Trust(TrustEntry::PasskeyLink { .. })));
    assert!(link.send.iter().any(|m| matches!(m, MeshMsg::Request(_))), "asks to be wrapped in");

    let mut wrap = Accepted::default();
    for m in &link.send {
        wrap.merge(a.accept(dup(m)));
    }
    assert_eq!(a.trust().role(&b.my_id()), Some(Role::Admin), "the owner verified the passkey offline");
    deliver(&wrap, &mut b);
    assert!(b.can_read(), "the owner wrapped the linked device into the epoch");
    assert_eq!(b.accept(dup(&early)).apply.len(), 1, "it opens content sealed before it linked");

    deliver(&claim, &mut c);
    c.accept(dup(&link.send[0]));
    assert!(c.trust().is_authorized(&b.my_id()) && !c.authorized(), "c verifies b's link; it authorizes b, not c");
}

/// One browser founds two boards with its one passkey: a link made for board 1
/// doesn't authorize the device on board 2.
#[wasm_bindgen_test]
fn a_passkey_link_is_scoped_to_its_board() {
    let (topic_1, topic_2) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
    let mut owner_1 = Auth::load(DeviceKey::from_seed(&[86; 32]), BoardBinding::legacy(topic_1));
    let mut owner_2 = Auth::load(DeviceKey::from_seed(&[86; 32]), BoardBinding::legacy(topic_2));
    let mut phone = Auth::load(DeviceKey::from_seed(&[87; 32]), BoardBinding::legacy(topic_1));
    let (sk, cred) = soft_passkey(1, "localhost");
    let (_, claim_1) = owner_1.claim_with_passkey(cred.clone());
    assert!(owner_2.claim_with_passkey(cred.clone()).0);
    deliver(&claim_1, &mut phone);
    let (challenge, nonce, _) = phone.passkey_link_ask("localhost").expect("a passkey to link with");
    let link = phone.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
    owner_1.accept(dup(&link.send[0]));
    owner_2.accept(dup(&link.send[0]));
    assert!(owner_1.trust().is_authorized(&phone.my_id()), "linked on board 1");
    assert!(!owner_2.trust().is_authorized(&phone.my_id()), "but not on board 2");
}

/// A passkey whose registrant was removed can't link anyone, so it's no longer
/// offered (no "Link with my passkey" button, no ceremony).
#[wasm_bindgen_test]
fn a_removed_registrants_passkey_is_not_offered() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut a = Auth::load(DeviceKey::from_seed(&[88; 32]), BoardBinding::legacy(topic));
    let mut b = Auth::load(DeviceKey::from_seed(&[89; 32]), BoardBinding::legacy(topic));
    let mut c = Auth::load(DeviceKey::from_seed(&[90; 32]), BoardBinding::legacy(topic));
    let claim = a.lock_as_author().expect("unclaimed board locks");
    deliver(&claim, &mut b);
    deliver(&claim, &mut c);
    let admin_b = a.identity().grant(b.my_id(), Role::Admin, Auth::fresh_nonce());
    a.add_trust(admin_b.clone());
    b.add_trust(admin_b.clone());
    c.add_trust(admin_b);
    let (registered, reg) = b.claim_with_passkey(soft_passkey(1, "localhost").1);
    assert!(registered, "an Admin registers its passkey");
    deliver(&reg, &mut c);
    assert!(c.passkey_link_ask("localhost").is_some(), "offered while b is an Admin");

    let removed = a.make_revoke(b.my_id()).expect("owner removes b");
    deliver(&removed, &mut c);
    assert!(c.passkeys_for("localhost").is_empty(), "b's passkey can't link anymore");
    assert!(c.passkey_link_ask("localhost").is_none(), "so it isn't offered");
}

/// The same assertion with the other valid ECDSA signature, `(r, n−s)`.
fn with_other_s(a: &PasskeyAssertion) -> PasskeyAssertion {
    let sig = p256::ecdsa::Signature::from_der(&a.signature).unwrap();
    let (r, s) = sig.split_scalars();
    let flipped = p256::ecdsa::Signature::from_scalars(r, -s).unwrap();
    PasskeyAssertion { signature: flipped.to_der().as_bytes().to_vec(), ..a.clone() }
}

/// A removed passkey-linked device re-sending its old link with the other valid
/// ECDSA signature neither re-adds itself nor gets the copy stored (or re-sent
/// to neighbors) as a new entry.
#[wasm_bindgen_test]
fn a_removed_devices_passkey_link_resent_with_the_other_s_is_ignored() {
    // One board (one topic) for both devices: load both before anything is
    // persisted, so neither starts from the other's stored log.
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut a = Auth::load(DeviceKey::from_seed(&[84; 32]), BoardBinding::legacy(topic));
    let mut b = Auth::load(DeviceKey::from_seed(&[85; 32]), BoardBinding::legacy(topic));
    let (sk, cred) = soft_passkey(1, "localhost");
    let (_, claim) = a.claim_with_passkey(cred.clone());
    deliver(&claim, &mut b);
    let (challenge, nonce, _) = b.passkey_link_ask("localhost").expect("a passkey to link with");
    let link = b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
    let MeshMsg::Trust(entry) = dup(&link.send[0]) else { panic!("the link goes first") };
    a.accept(MeshMsg::Trust(entry.clone()));
    assert!(a.trust().is_authorized(&b.my_id()));
    a.make_revoke(b.my_id()).expect("owner removes b");
    let stored = a.entries().len();

    let TrustEntry::PasskeyLink { device, cred_id, nonce, assertion } = entry else { panic!("a passkey link") };
    let resent = TrustEntry::PasskeyLink { device, cred_id, nonce, assertion: with_other_s(&assertion) };
    a.accept(MeshMsg::Trust(resent));
    assert!(!a.trust().is_authorized(&b.my_id()), "the removed device stays removed");
    assert_eq!(a.entries().len(), stored, "the re-signed copy isn't stored or re-sent");
}

/// `riftpipe:auth` fires on session attach/detach and every local auth/membership/access-mode
/// mutation, listeners can synchronously query `authState`/`boardMembers`/`pendingRequests`
/// inside the callback without RefCell conflicts, and no-op mutations do not fire spuriously.
#[wasm_bindgen_test]
async fn auth_event_fires_on_local_mutations_and_session_lifecycle() {
    use crate::network::gossip::loop_driver::WindowListener;
    use crate::network::gossip::node::Node;
    use crate::network::gossip::session::{
        active_auth_state, active_grant, active_lock, active_members, active_pending_requests,
        active_revoke, active_set_access, clear_active, gossip_agent, set_active, GossipTreeSync,
    };
    use crate::network::gossip::store::hex32;
    use iroh::SecretKey;
    use riftpipe_core::security::crypto::{generate_secret, topic_from_secret, BoardSecret};
    use riftpipe_core::sync::Syncer;

    clear_active();
    let snapshots: Rc<RefCell<Vec<(serde_json::Value, serde_json::Value, serde_json::Value)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let sink = snapshots.clone();
    let _listen = WindowListener::add("riftpipe:auth", move |_| {
        // Synchronously read all three auth query exports inside the event callback to prove
        // no `GOSSIP` or `Auth` `RefCell` borrows are held when `riftpipe:auth` dispatches.
        let state: serde_json::Value = serde_json::from_str(&active_auth_state()).expect("authState json");
        let members: serde_json::Value = serde_json::from_str(&active_members()).expect("boardMembers json");
        let pending: serde_json::Value = serde_json::from_str(&active_pending_requests()).expect("pendingRequests json");
        sink.borrow_mut().push((state, members, pending));
    });

    let node = Node::bind(SecretKey::generate()).await.expect("bind");
    let secret = generate_secret();
    let topic = topic_from_secret(&secret);
    let owner = DeviceKey::from_seed(&[121; 32]);
    let peer_id = DeviceKey::from_seed(&[122; 32]).id();
    let mesh = node.join(BoardSecret::Legacy(secret), None, &[]).await.expect("join");
    let auth = Auth::load_authoritative(owner, BoardBinding::legacy(topic), false).await.expect("load auth");
    set_active(GossipTreeSync::new(mesh, Syncer::new(gossip_agent()), Rc::new(|_| {}), auth));

    assert_eq!(snapshots.borrow().len(), 1, "set_active dispatches riftpipe:auth");
    assert_eq!(snapshots.borrow()[0].0["locked"], false);
    assert_eq!(snapshots.borrow()[0].0["device"], hex32(&DeviceKey::from_seed(&[121; 32]).id()));

    // Lock board (claim).
    assert!(active_lock().await.expect("lock"));
    assert_eq!(snapshots.borrow().len(), 2, "lock dispatches riftpipe:auth");
    assert_eq!(snapshots.borrow().last().unwrap().0["locked"], true);
    assert_eq!(snapshots.borrow().last().unwrap().0["isAuthor"], true);
    assert_eq!(snapshots.borrow().last().unwrap().0["access"], "restricted");
    assert_eq!(snapshots.borrow().last().unwrap().1.as_array().unwrap().len(), 1);

    // Second lock is a no-op and must not fire spuriously.
    assert!(!active_lock().await.expect("second lock"));
    assert_eq!(snapshots.borrow().len(), 2, "no-op lock does not fire riftpipe:auth");

    // Grant peer.
    assert!(active_grant(peer_id).await.expect("grant"));
    assert_eq!(snapshots.borrow().len(), 3, "grant dispatches riftpipe:auth");
    let members = snapshots.borrow().last().unwrap().1.as_array().unwrap().clone();
    assert_eq!(members.len(), 2);
    assert!(members.iter().any(|m| m["device"] == hex32(&peer_id)));

    // Access mode change (restricted -> viewer), then no-op (viewer -> viewer).
    assert!(active_set_access(AccessMode::LinkViewer).await.expect("set viewer"));
    assert_eq!(snapshots.borrow().len(), 4, "access mode change dispatches riftpipe:auth");
    assert_eq!(snapshots.borrow().last().unwrap().0["access"], "viewer");
    assert!(!active_set_access(AccessMode::LinkViewer).await.expect("same mode"));
    assert_eq!(snapshots.borrow().len(), 4, "no-op set_access does not fire riftpipe:auth");

    // Revoke peer, then no-op revoke.
    assert!(active_revoke(peer_id).await.expect("revoke"));
    assert_eq!(snapshots.borrow().len(), 5, "revoke dispatches riftpipe:auth");
    assert_eq!(snapshots.borrow().last().unwrap().1.as_array().unwrap().len(), 1);
    assert!(!active_revoke(peer_id).await.expect("already revoked"));
    assert_eq!(snapshots.borrow().len(), 5, "no-op revoke does not fire riftpipe:auth");

    // Detach session, then second detach is a no-op.
    clear_active();
    assert_eq!(snapshots.borrow().len(), 6, "clear_active dispatches riftpipe:auth");
    assert_eq!(snapshots.borrow().last().unwrap().0["device"], "");
    assert!(snapshots.borrow().last().unwrap().1.as_array().unwrap().is_empty());
    clear_active();
    assert_eq!(snapshots.borrow().len(), 6, "second clear_active is a no-op");
}

/// `riftpipe:auth` fires on incoming peer join requests, trust entries, epoch wraps, local
/// `requestAccess`, and claim delegation, and does not fire on duplicate or unrelated messages.
#[wasm_bindgen_test]
async fn auth_event_fires_on_remote_trust_requests_delegation_and_not_on_noops() {
    use crate::network::gossip::loop_driver::WindowListener;
    use crate::network::gossip::node::Node;
    use crate::network::gossip::session::{
        accept_claim_delegation, active_auth_state, active_grant, active_lock, active_members,
        active_pending_requests, active_request_access, clear_active, gossip_agent, set_active,
        GossipTreeSync, GOSSIP,
    };
    use crate::network::gossip::store::{hex32, TrustAction};
    use crate::network::gossip::text_recovery::Publish;
    use iroh::SecretKey;
    use riftpipe_core::security::crypto::{generate_secret, topic_from_secret, BoardSecret};
    use riftpipe_core::sync::Syncer;

    clear_active();
    let snapshots: Rc<RefCell<Vec<(serde_json::Value, serde_json::Value, serde_json::Value)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let sink = snapshots.clone();
    let _listen = WindowListener::add("riftpipe:auth", move |_| {
        let state: serde_json::Value = serde_json::from_str(&active_auth_state()).expect("authState json");
        let members: serde_json::Value = serde_json::from_str(&active_members()).expect("boardMembers json");
        let pending: serde_json::Value = serde_json::from_str(&active_pending_requests()).expect("pendingRequests json");
        sink.borrow_mut().push((state, members, pending));
    });

    let node = Node::bind(SecretKey::generate()).await.expect("bind");
    let secret = generate_secret();
    let topic = topic_from_secret(&secret);
    let owner_key = DeviceKey::from_seed(&[123; 32]);
    let peer_key = DeviceKey::from_seed(&[124; 32]);
    let peer_id = peer_key.id();
    let mesh = node.join(BoardSecret::Legacy(secret), None, &[]).await.expect("join");
    let auth = Auth::load_authoritative(owner_key, BoardBinding::legacy(topic), false).await.expect("load owner");
    set_active(GossipTreeSync::new(mesh, Syncer::new(gossip_agent()), Rc::new(|_| {}), auth));
    assert!(active_lock().await.expect("owner locks"));
    snapshots.borrow_mut().clear();

    let owner_lane = GOSSIP.with(|c| c.borrow().as_ref().unwrap().text.clone());
    // Incoming peer join request fires riftpipe:auth.
    let req1 = JoinRequest::create(&peer_key, "Bob");
    owner_lane.clone().process(TrustAction::Refresh, Some(MeshMsg::Request(req1.clone())), None, Publish::None).await.expect("req1");
    assert_eq!(snapshots.borrow().len(), 1, "incoming join request fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[0].2[0]["device"], hex32(&peer_id));
    assert_eq!(snapshots.borrow()[0].2[0]["name"], "Bob");

    // Duplicate identical join request must not fire.
    owner_lane.clone().process(TrustAction::Refresh, Some(MeshMsg::Request(req1)), None, Publish::None).await.expect("dup req");
    assert_eq!(snapshots.borrow().len(), 1, "duplicate join request does not fire");

    // Re-signed join request with updated display name fires.
    let req2 = JoinRequest::create(&peer_key, "Bobby");
    owner_lane.clone().process(TrustAction::Refresh, Some(MeshMsg::Request(req2)), None, Publish::None).await.expect("req2");
    assert_eq!(snapshots.borrow().len(), 2, "updated join request fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[1].2[0]["name"], "Bobby");

    // Unrelated content message and no-op refresh must not fire.
    let unrelated = MeshMsg::Sync(SyncMsg::Lww { path: "note.txt".into(), version: 1, bytes: b"hi".to_vec() });
    owner_lane.clone().process(TrustAction::Refresh, Some(unrelated), None, Publish::None).await.expect("unrelated");
    owner_lane.clone().process(TrustAction::Refresh, None, None, Publish::None).await.expect("noop refresh");
    assert_eq!(snapshots.borrow().len(), 2, "unrelated content and no-op refresh do not fire");

    // Grant clears pending request and adds member.
    assert!(active_grant(peer_id).await.expect("grant peer"));
    assert_eq!(snapshots.borrow().len(), 3, "grant fires riftpipe:auth");
    assert!(snapshots.borrow()[2].2.as_array().unwrap().is_empty(), "pending request cleared");
    let (genesis_entry, grant_entry, wrapped_epoch) = GOSSIP.with(|c| {
        let guard = c.borrow();
        let a = guard.as_ref().unwrap().auth.borrow();
        (a.entries()[0].clone(), a.entries()[1].clone(), a.epochs().announces().last().unwrap().clone())
    });

    // Switch to peer on a separate topic (fresh recovery ledger) to test incoming peer trust,
    // local requestAccess, incoming grant, and incoming wrapped epoch.
    clear_active();
    let peer_secret = generate_secret();
    let peer_topic = topic_from_secret(&peer_secret);
    let peer_mesh = node.join(BoardSecret::Legacy(peer_secret), None, &[]).await.expect("join peer");
    let peer_auth = Auth::load_authoritative(DeviceKey::from_seed(&[124; 32]), BoardBinding::legacy(peer_topic), false).await.expect("load peer");
    set_active(GossipTreeSync::new(peer_mesh, Syncer::new(gossip_agent()), Rc::new(|_| {}), peer_auth));
    snapshots.borrow_mut().clear();
    let peer_lane = GOSSIP.with(|c| c.borrow().as_ref().unwrap().text.clone());

    // Incoming genesis trust entry fires; duplicate genesis does not.
    peer_lane.clone().process(TrustAction::Receive(genesis_entry.clone()), None, None, Publish::None).await.expect("recv genesis");
    assert_eq!(snapshots.borrow().len(), 1, "incoming genesis fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[0].0["locked"], true);
    assert_eq!(snapshots.borrow()[0].0["authorized"], false);
    peer_lane.clone().process(TrustAction::Receive(genesis_entry), None, None, Publish::None).await.expect("dup genesis");
    assert_eq!(snapshots.borrow().len(), 1, "duplicate genesis does not fire");

    // Local requestAccess fires.
    assert!(active_request_access("Bob"));
    assert_eq!(snapshots.borrow().len(), 2, "requestAccess fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[1].0["requested"], true);
    assert_eq!(snapshots.borrow()[1].0["myRequest"]["name"], "Bob");

    // Incoming grant authorizes peer and clears myRequest.
    peer_lane.clone().process(TrustAction::Receive(grant_entry), None, None, Publish::None).await.expect("recv grant");
    assert_eq!(snapshots.borrow().len(), 3, "incoming grant fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[2].0["authorized"], true);
    assert_eq!(snapshots.borrow()[2].0["requested"], false);
    assert_eq!(snapshots.borrow()[2].0["canRead"], false);
    assert!(!active_request_access("Bob"), "already authorized requestAccess is a no-op");
    assert_eq!(snapshots.borrow().len(), 3, "rejected requestAccess does not fire");

    // Incoming wrapped epoch enables reading; duplicate epoch does not fire.
    peer_lane.clone().process(TrustAction::Refresh, Some(MeshMsg::Epoch(wrapped_epoch.clone())), None, Publish::None).await.expect("recv epoch");
    assert_eq!(snapshots.borrow().len(), 4, "incoming wrapped epoch fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[3].0["canRead"], true);
    assert_eq!(snapshots.borrow()[3].0["epoch"], 1);
    peer_lane.clone().process(TrustAction::Refresh, Some(MeshMsg::Epoch(wrapped_epoch)), None, Publish::None).await.expect("dup epoch");
    assert_eq!(snapshots.borrow().len(), 4, "duplicate epoch does not fire");

    // Creator-bound v2 board: acceptClaimDelegation fires riftpipe:auth once, duplicate does not.
    clear_active();
    let creator = DeviceKey::from_seed(&[125; 32]);
    let delegate = DeviceKey::from_seed(&[126; 32]);
    let v2_secret = generate_secret();
    let v2_topic = topic_from_secret(&v2_secret);
    let v2_binding = BoardBinding::creator_bound(v2_topic, creator.id());
    let v2_mesh = node.join(BoardSecret::Legacy(v2_secret), None, &[]).await.expect("join v2");
    let v2_auth = Auth::load_authoritative(DeviceKey::from_seed(&[126; 32]), v2_binding, false).await.expect("load delegate");
    set_active(GossipTreeSync::new(v2_mesh, Syncer::new(gossip_agent()), Rc::new(|_| {}), v2_auth));
    snapshots.borrow_mut().clear();
    let token = creator.delegate_claim(&v2_topic, delegate.id(), [9; 16]).encode_token();
    assert!(accept_claim_delegation(token.clone()).expect("accept delegation"));
    assert_eq!(snapshots.borrow().len(), 1, "acceptClaimDelegation fires riftpipe:auth");
    assert_eq!(snapshots.borrow()[0].0["delegated"], true);
    assert_eq!(snapshots.borrow()[0].0["canClaim"], true);
    assert!(accept_claim_delegation(token).expect("dup delegation"));
    assert_eq!(snapshots.borrow().len(), 1, "duplicate delegation does not fire");
    assert!(!accept_claim_delegation("d1.invalid".into()).expect("invalid delegation"));
    assert_eq!(snapshots.borrow().len(), 1, "invalid delegation does not fire");

    clear_active();
}

/// A `Role::Viewer` on a `Restricted` board holds the epoch key (`authorized && can_read &&
/// !can_write && view_only`), decrypts sealed edits from the Admin, and cannot sign writes;
/// any forged write sealed under the epoch key by the Viewer is dropped by the Admin.
#[wasm_bindgen_test]
fn restricted_viewer_role_reads_sealed_state_and_cannot_write() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut admin = Auth::load(DeviceKey::from_seed(&[211; 32]), BoardBinding::legacy(topic));
    let mut viewer = Auth::load(DeviceKey::from_seed(&[212; 32]), BoardBinding::legacy(topic));

    let claim = admin.lock_as_author().expect("admin claims board");
    deliver(&claim, &mut viewer);
    admin.accept(viewer.request_access("Viewer").expect("viewer asks"));
    let g = admin.grant_role(viewer.my_id(), Role::Viewer).expect("admin grants Viewer");
    deliver(&g, &mut viewer);

    assert_eq!(viewer.mode(), AccessMode::Restricted);
    assert!(viewer.authorized(), "Viewer is authorized in the trust log");
    assert!(viewer.can_read(), "Viewer holds the epoch key and can read");
    assert!(!viewer.can_write(), "Viewer cannot write");
    assert!(viewer.view_only(), "Viewer is view_only on a Restricted board");

    // Admin seals an edit; Viewer decrypts and applies it.
    let admin_write = admin.sign(lww("board.bin")).expect("admin seals write");
    assert!(matches!(admin_write, MeshMsg::Sealed(_)));
    let v_acc = viewer.accept(dup(&admin_write));
    assert_eq!(v_acc.apply.len(), 1, "Viewer receives sealed edits from Admin");

    // Viewer's own Auth refuses to sign writes, but permits read-only Hello.
    assert!(viewer.sign(lww("rogue.bin")).is_none(), "Viewer cannot sign Lww");
    assert!(
        viewer
            .sign(SyncMsg::Delete {
                path: "board.bin".into(),
                ids: vec![1],
                seen: vec![],
                origin: None,
                vv: vec![],
                version: 2,
            })
            .is_none(),
        "Viewer cannot sign Delete"
    );
    let hello = viewer
        .sign(SyncMsg::Hello { versions: vec![], lww_versions: vec![] })
        .expect("Viewer signs sealed Hello");
    let h_acc = admin.accept(dup(&hello));
    assert!(h_acc.apply.is_empty());
    assert_eq!(h_acc.read_only.len(), 1, "Admin routes Viewer Hello to read_only");

    // Forged write signed by Viewer and sealed under the current epoch key is dropped by Admin.
    let v_key = DeviceKey::from_seed(&[212; 32]);
    let rogue_inner = MeshMsg::SignedSync(
        v_key.sign_write(postcard::to_allocvec(&lww("rogue.bin")).unwrap()),
    );
    let rogue_sealed = viewer
        .epochs()
        .seal(&rogue_inner, viewer.trust())
        .expect("viewer holds epoch key");
    let a_acc = admin.accept(rogue_sealed);
    assert!(a_acc.apply.is_empty(), "Admin drops rogue Viewer write");
    assert!(a_acc.read_only.is_empty(), "Admin drops rogue Viewer write from read_only");
    assert!(a_acc.drop_sync.is_empty(), "Admin drops rogue Viewer write from drop_sync");
}

/// A `Role::Drop` peer on a `Restricted` board routes in-prefix create/append messages into
/// `Accepted::drop_sync` on the Admin, while out-of-prefix writes and `Delete` messages are dropped.
#[wasm_bindgen_test]
fn restricted_drop_role_routes_in_prefix_to_drop_sync_and_rejects_out_of_prefix_and_deletes() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut admin = Auth::load(DeviceKey::from_seed(&[213; 32]), BoardBinding::legacy(topic));
    let mut dropper = Auth::load(DeviceKey::from_seed(&[214; 32]), BoardBinding::legacy(topic));

    let claim = admin.lock_as_author().expect("admin claims board");
    deliver(&claim, &mut dropper);
    admin.accept(dropper.request_access("Dropper").expect("dropper asks"));
    let g = admin
        .grant_drop(dropper.my_id(), "drop-aabbccdd/".to_string())
        .expect("admin grants Drop");
    deliver(&g, &mut dropper);

    assert!(dropper.authorized());
    assert!(!dropper.can_read(), "Drop peer cannot read board state");
    assert!(dropper.can_write(), "Drop peer can write under its drop prefix");

    // In-prefix create -> Admin routes to drop_sync (never apply or read_only).
    let in_prefix = dropper
        .sign(lww("drop-aabbccdd/file.bin"))
        .expect("dropper seals in-prefix write");
    let acc_ok = admin.accept(dup(&in_prefix));
    assert!(acc_ok.apply.is_empty(), "Drop write must not enter apply");
    assert!(acc_ok.read_only.is_empty(), "Drop write must not enter read_only");
    assert_eq!(acc_ok.drop_sync.len(), 1, "in-prefix Drop write enters drop_sync");

    // Out-of-prefix write and Delete (forged & sealed with Drop's epoch key) -> dropped by Admin.
    let d_key = DeviceKey::from_seed(&[214; 32]);
    let seal_as_drop = |msg: &SyncMsg| -> MeshMsg {
        let signed = MeshMsg::SignedSync(d_key.sign_write(postcard::to_allocvec(msg).unwrap()));
        dropper
            .epochs()
            .seal(&signed, dropper.trust())
            .expect("dropper holds epoch key")
    };

    for forged in [
        seal_as_drop(&lww("other/escape.bin")),
        seal_as_drop(&SyncMsg::Delete {
            path: "drop-aabbccdd/file.bin".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: 2,
        }),
        seal_as_drop(&SyncMsg::Hello {
            versions: vec![],
            lww_versions: vec![],
        }),
    ] {
        let acc = admin.accept(forged);
        assert!(acc.apply.is_empty());
        assert!(acc.read_only.is_empty());
        assert!(acc.drop_sync.is_empty());
    }
}
