use super::{dup, hear, soft_passkey};
use crate::network::gossip::auth::{
    storage_error, Accepted, Auth, CLAIM_CREATOR_ONLY_ERROR, CLAIM_SYNCING_ERROR, SAVE_AUTH_ERROR,
    SAVE_REVOKE_ERROR,
};
use crate::network::gossip::loop_driver::Out;
use crate::network::gossip::node::Node;
use crate::network::gossip::session::{
    accept_claim_delegation, active_claim_ready, clear_active, gossip_agent, lane_trust,
    set_active, GossipTreeSync, GOSSIP,
};
use crate::network::gossip::store::{
    clear_delegation, delegation_store_key, epoch_store_key, load_delegation, load_trust_entries,
    load_trust_locked, local_storage, ordered_auth, store_hex_postcard, trust_action,
    trust_entry_id, trust_store_key, TrustAction, LEGACY_TRUST_STORE_KEY,
};
use crate::network::gossip::text_recovery::MeshText;
use crate::sync::recovery::{with_recovery_lock, SessionRebirths};
use iroh::SecretKey;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role, TrustEntry};
use riftpipe_core::sync::outqueue::OutQueue;
use riftpipe_core::sync::recovery::{Lookup, RecoveryState, RevokeIntent};
use riftpipe_core::sync::MeshMsg;
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen_test::*;

/// A trust refresh reads the ledger in the recovery lock (tk_1325ef64): a sibling tab's committed
/// write (here with no `storage` event and no wake, a bare prepared revoke included) is installed
/// by the very next refresh, an unreadable ledger fails it, and a refresh that finds the ledger's
/// trust and the stored epochs as last installed installs and sends nothing.
#[wasm_bindgen_test]
async fn recovery_web_refresh_installs_only_a_changed_ledger() {
    use riftpipe_core::{security::crypto::generate_secret, security::provenance::device_agent, sync::Syncer};
    let topic = generate_secret();
    let binding = BoardBinding::legacy(topic);
    let seed = [93; 32];
    let device = DeviceKey::from_seed(&seed).id();
    let target = DeviceKey::from_seed(&[94; 32]).id();
    let other_target = DeviceKey::from_seed(&[95; 32]).id();
    let sy = Rc::new(RefCell::new(Syncer::new(device_agent(&device, 1))));
    let session = Rc::new(());
    let load = || Auth::load_authoritative(DeviceKey::from_seed(&seed), binding, false);
    let tab = Rc::new(RefCell::new(load().await.unwrap()));
    // (installed, messages to send)
    let refresh = |au: &Rc<RefCell<Auth>>| {
        let (au, sy, session) = (au.clone(), sy.clone(), Rc::downgrade(&session));
        async move {
            let installs = au.borrow().installs;
            let (ok, acc) = trust_action(binding, au.clone(), sy, session, TrustAction::Refresh).await.unwrap();
            assert!(!ok);
            let installed = au.borrow().installs > installs;
            (installed, acc.send.len())
        }
    };
    // A sibling tab of this browser (the same device) changes the ledger on its own connection.
    async fn sibling_writes(binding: BoardBinding, seed: [u8; 32], change: impl FnOnce(&mut RecoveryState, &mut Auth)) {
        let device = DeviceKey::from_seed(&seed).id();
        let mut state = with_recovery_lock(binding.topic, move |lock| async move {
            let Lookup::Found(s) = lock.load(device).await else { panic!("no ledger") };
            Ok(s)
        })
        .await
        .unwrap();
        let mut sibling = ordered_auth(binding, seed, state.accepted_trust().unwrap()).unwrap();
        change(&mut state, &mut sibling);
        crate::sync::recovery::put_ledger_as_sibling(&binding.topic, &state).await.unwrap();
    }
    assert_eq!(refresh(&tab).await, (false, 0), "nothing changed since the load");

    sibling_writes(binding, seed, |state, sibling| {
        sibling.add_trust(sibling.identity().genesis());
        state.set_accepted_trust(sibling.entries().to_vec()).unwrap();
    })
    .await;
    assert!(refresh(&tab).await.0, "the sibling's claim");
    assert!(tab.borrow().trust().founder().is_some());
    // Now an admin of a claimed board, that refresh started this tab's first epoch and stored it:
    // already in this Auth, so the next refresh has nothing to install.
    assert_eq!(refresh(&tab).await, (false, 0), "this tab's own new epoch");

    sibling_writes(binding, seed, move |state, sibling| {
        sibling.add_trust(sibling.identity().grant(target, Role::Member, Auth::fresh_nonce()));
        state.set_accepted_trust(sibling.entries().to_vec()).unwrap();
    })
    .await;
    assert!(refresh(&tab).await.0, "the sibling's grant");
    assert!(tab.borrow().trust().is_authorized(&target));
    assert_eq!(refresh(&tab).await, (false, 0));

    // The sibling prepares a revoke and dies before finishing it.
    let cut = sy.borrow().snapshot_revoked(target);
    sibling_writes(binding, seed, move |state, sibling| {
        let intent = RevokeIntent::new(sibling.prepare_revoke(target).unwrap(), cut);
        state.prepare_revoke(intent, sibling.trust()).unwrap();
    })
    .await;
    assert!(refresh(&tab).await.0, "the sibling's prepared revoke");
    assert!(tab.borrow().trust().is_revoked(&target));
    with_recovery_lock(topic, move |lock| async move {
        let Lookup::Found(s) = lock.load(device).await else { panic!("no ledger") };
        assert!(s.prepared_revoke().is_none(), "the refresh finished it");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(refresh(&tab).await, (false, 0));

    // Another session in this tab grants: the ledger alone carries it.
    let other = Rc::new(RefCell::new(load().await.unwrap()));
    assert!(trust_action(binding, other, sy.clone(), Rc::downgrade(&session), TrustAction::Grant(other_target)).await.unwrap().0);
    assert!(!tab.borrow().trust().is_authorized(&other_target));
    assert!(refresh(&tab).await.0, "the other session's grant");
    assert!(tab.borrow().trust().is_authorized(&other_target));
    assert_eq!(refresh(&tab).await, (false, 0));

    // The same ledger with changed stored epochs installs again.
    let key = epoch_store_key(&topic);
    local_storage().unwrap().remove_item(&key).unwrap();
    assert!(refresh(&tab).await.0, "the stored epochs changed");
    assert_eq!(refresh(&tab).await, (false, 0));

    // An unreadable ledger fails the refresh: it never stands in for what was installed.
    crate::sync::recovery::put_unreadable_ledger_as_sibling(&topic).await.unwrap();
    let failed = trust_action(binding, tab.clone(), sy.clone(), Rc::downgrade(&session), TrustAction::Refresh).await;
    assert!(matches!(failed, Err(e) if e.as_string().as_deref() == Some(SAVE_AUTH_ERROR)));
}

#[wasm_bindgen_test]
async fn recovery_web_revoke_crash() {
    use riftpipe_core::{security::crypto::generate_secret, security::provenance::device_agent, sync::Syncer};
    let topic = generate_secret();
    let binding = BoardBinding::legacy(topic);
    let seed = [87; 32];
    let device = DeviceKey::from_seed(&seed).id();
    let target = DeviceKey::from_seed(&[88; 32]).id();
    let mut other = Syncer::new(device_agent(&target, 1));
    let mut sy = Syncer::new(device_agent(&device, 1));
    sy.receive(other.local_text("cut.md", "before removal\n").unwrap());
    let original_cut = sy.snapshot_revoked(target);
    let sy = Rc::new(RefCell::new(sy));
    let signer = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&seed), binding, false).await.unwrap()));
    let session = Rc::new(());
    for action in [TrustAction::Claim, TrustAction::Grant(target)] {
        assert!(trust_action(binding, signer.clone(), sy.clone(), Rc::downgrade(&session), action).await.unwrap().0);
    }
    let old_mirror = local_storage().unwrap().get_item(&trust_store_key(&topic)).unwrap().unwrap();
    let old_epochs = signer.borrow().epochs().announces().len();
    crate::sync::recovery::abort_next_write(topic);
    let refused = trust_action(binding, signer.clone(), sy.clone(), Rc::downgrade(&session), TrustAction::Revoke(target)).await;
    assert!(matches!(refused, Err(e) if e.as_string().as_deref() == Some(SAVE_REVOKE_ERROR)));
    assert!(signer.borrow().trust().is_authorized(&target));
    assert_eq!(signer.borrow().epochs().announces().len(), old_epochs, "refused revoke cannot rotate or dispatch");

    let intent = RevokeIntent::new(signer.borrow().prepare_revoke(target).unwrap(), original_cut.clone());
    let exact = trust_entry_id(&intent.entry);
    let id = intent.id;
    with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |s| {
            let authoritative = ordered_auth(binding, seed, s.accepted_trust().unwrap())?;
            s.prepare_revoke(intent, authoritative.trust()).map_err(storage_error)
        }).await
    }).await.unwrap(); // stop after prepare, before the mirror and dispatch
    drop((session, signer));
    assert_eq!(local_storage().unwrap().get_item(&trust_store_key(&topic)).unwrap().as_deref(), Some(old_mirror.as_str()));

    with_recovery_lock(topic, move |lock| async move {
        let state = load_trust_locked(&lock, binding, device).await?;
        assert_eq!(state.cuts()[&target].revoke_id, id);
        assert_eq!(state.cuts()[&target].cut, original_cut);
        assert!(state.accepted_trust().unwrap().iter().any(|e| trust_entry_id(e) == exact));
        Ok(())
    }).await.unwrap(); // stop again after updating the mirror, before any dispatch
    let waiting = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&seed), binding, true).await.unwrap()));
    assert!(waiting.borrow().trust().is_revoked(&target));
    let session = Rc::new(());
    assert!(trust_action(binding, waiting.clone(), sy.clone(), Rc::downgrade(&session), TrustAction::Grant(target)).await.unwrap().0);
    // A lagged storage notice carries no authority over the ordered IDB log.
    local_storage().unwrap().set_item(&trust_store_key(&topic), &old_mirror).unwrap();
    trust_action(binding, waiting.clone(), sy, Rc::downgrade(&session), TrustAction::Refresh).await.unwrap();
    assert!(waiting.borrow().trust().is_authorized(&target));
    with_recovery_lock(topic, move |lock| async move {
        let Lookup::Found(s) = lock.load(device).await else { panic!("missing board") };
        assert!(!s.cuts().contains_key(&target));
        assert_eq!(s.accepted_trust().unwrap().iter().filter(|e| trust_entry_id(e) == exact).count(), 1);
        Ok(())
    }).await.unwrap();
}

#[wasm_bindgen_test]
async fn creator_bound_stray_claim_rejected_on_third_device() {
    let a_key = DeviceKey::from_seed(&[131; 32]);
    let b_key = DeviceKey::from_seed(&[132; 32]);
    let c_key = DeviceKey::from_seed(&[133; 32]);
    let board = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding = BoardBinding::from_secret(&board);

    let stray = Accepted {
        apply: vec![],
        read_only: vec![],
        drop_sync: vec![],
        send: vec![
            MeshMsg::Trust(b_key.bound_genesis(&binding.topic, None)),
            MeshMsg::Trust(b_key.genesis()),
        ],
        send_full_state: false,
        auth_changed: false,
    };
    let creator_claim = Accepted {
        apply: vec![],
        read_only: vec![],
        drop_sync: vec![],
        send: vec![MeshMsg::Trust(a_key.bound_genesis(&binding.topic, None))],
        send_full_state: false,
        auth_changed: false,
    };

    let session = Rc::new(());
    let c = Rc::new(RefCell::new(
        Auth::load_authoritative(c_key, binding, false).await.unwrap(),
    ));
    hear(binding, &c, &session, &stray).await;
    assert!(c.borrow().trust().founder().is_none(), "stray claims from non-creator are rejected");
    assert!(c.borrow().entries().is_empty());

    hear(binding, &c, &session, &creator_claim).await;
    assert_eq!(c.borrow().trust().founder(), Some(a_key.id()));

    let reloaded = Auth::load_authoritative(DeviceKey::from_seed(&[133; 32]), binding, true)
        .await
        .unwrap();
    assert_eq!(reloaded.trust().founder(), Some(a_key.id()));
}

#[wasm_bindgen_test]
async fn creator_bound_delegated_claim_accepted_and_prefilter_rejects_invalid() {
    use crate::network::rendezvous::{DiscoveryMode, WebDiscovery};

    let a_key = DeviceKey::from_seed(&[141; 32]);
    let b_key = DeviceKey::from_seed(&[142; 32]);
    let x_key = DeviceKey::from_seed(&[143; 32]);
    let c_key = DeviceKey::from_seed(&[144; 32]);
    let board = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding = BoardBinding::from_secret(&board);
    clear_delegation(&binding.topic);

    // Pre-filter negatives on unclaimed browser B.
    let mut b = Auth::load_authoritative(DeviceKey::from_seed(&[142; 32]), binding, false)
        .await
        .unwrap();
    let wrong_delegate = a_key.delegate_claim(&binding.topic, x_key.id(), [1; 16]);
    assert!(!b.ingest_gossip_delegation(wrong_delegate));
    assert!(b.delegation().is_none());
    assert!(local_storage()
        .unwrap()
        .get_item(&delegation_store_key(&binding.topic))
        .unwrap()
        .is_none());

    let mut bad_sig = a_key.delegate_claim(&binding.topic, b_key.id(), [1; 16]);
    bad_sig.sig[0] ^= 0xff;
    assert!(!b.ingest_gossip_delegation(bad_sig));
    assert!(b.delegation().is_none());
    assert!(local_storage()
        .unwrap()
        .get_item(&delegation_store_key(&binding.topic))
        .unwrap()
        .is_none());

    let mut b_claimed = Auth::load_authoritative(DeviceKey::from_seed(&[142; 32]), binding, false)
        .await
        .unwrap();
    b_claimed.add_trust(a_key.bound_genesis(&binding.topic, None));
    let d1 = a_key.delegate_claim(&binding.topic, b_key.id(), [2; 16]);
    assert!(!b_claimed.ingest_gossip_delegation(d1.clone()));
    assert!(b_claimed.delegation().is_none());

    assert!(b.ingest_gossip_delegation(d1.clone()));
    assert_eq!(b.delegation(), Some(&d1));
    let d2 = a_key.delegate_claim(&binding.topic, b_key.id(), [3; 16]);
    assert!(!b.ingest_gossip_delegation(d2));
    assert_eq!(b.delegation(), Some(&d1));
    assert_eq!(load_delegation(&binding, &b_key.id()), Some(d1.clone()));

    // Positive path: offline active session + d1. token + catch-up bypass + claim + third device.
    clear_delegation(&binding.topic);
    clear_active();
    let cfg = WebDiscovery {
        mode: DiscoveryMode::Dht,
        pkarr_relays: Some(vec![]),
        ..Default::default()
    };
    let node = Node::bind_with(SecretKey::generate(), &cfg)
        .await
        .expect("bind");
    let mesh = node.join(board, None, &[]).await.expect("join");
    let b_auth = Auth::load_authoritative(DeviceKey::from_seed(&[142; 32]), binding, false)
        .await
        .unwrap();
    set_active(GossipTreeSync::new(
        mesh,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(|_| {}),
        b_auth,
    ));

    GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref().unwrap();
        let v: serde_json::Value = serde_json::from_str(&bs.auth_state()).unwrap();
        assert_eq!(v["canClaim"], false);
    });
    assert_eq!(accept_claim_delegation("d1.invalid".into()), Ok(false));
    assert_eq!(accept_claim_delegation(d1.encode_token()), Ok(true));
    assert_eq!(load_delegation(&binding, &b_key.id()), Some(d1.clone()));
    GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref().unwrap();
        let v: serde_json::Value = serde_json::from_str(&bs.auth_state()).unwrap();
        assert_eq!(v["canClaim"], true);
        assert_eq!(v["delegated"], true);
    });

    let session = Rc::new(());
    let sy = Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new(gossip_agent())));
    let b_rc = Rc::new(RefCell::new(
        Auth::load_authoritative(DeviceKey::from_seed(&[142; 32]), binding, false)
            .await
            .unwrap(),
    ));
    assert_eq!(b_rc.borrow().delegation(), Some(&d1));
    let (wake, _) = futures_channel::mpsc::unbounded();
    let mesh = Rc::new(RefCell::new(riftpipe_core::sync::session::MeshSession::new(
        riftpipe_core::sync::session::MeshSessionConfig {
            my_id: [9; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        riftpipe_core::network::reconnect::PeerBook::new(binding.topic),
    )));
    let text = MeshText::new(
        binding.topic,
        sy.clone(),
        b_rc.clone(),
        mesh,
        Rc::downgrade(&session),
        Rc::new(std::cell::Cell::new(false)),
        Out {
            q: Rc::new(RefCell::new(OutQueue::new())),
            wake,
        },
        Rc::new(|_| {}),
        SessionRebirths::default(),
        true,
        [9; 32],
    );
    assert!(!text.claim_waits_for_catch_up());

    let (ok, acc) = trust_action(binding, b_rc.clone(), sy, Rc::downgrade(&session), TrustAction::Claim)
        .await
        .expect("delegated claim");
    assert!(ok);
    assert!(acc.send.iter().any(|m| matches!(
        m,
        MeshMsg::Trust(TrustEntry::BoundGenesis {
            founder,
            delegation: Some(got_d),
            ..
        }) if *founder == b_key.id() && *got_d == d1
    )));
    assert!(b_rc.borrow().delegation().is_none());
    assert!(local_storage()
        .unwrap()
        .get_item(&delegation_store_key(&binding.topic))
        .unwrap()
        .is_none());

    let mut c = Auth::new(c_key, binding);
    assert!(c.trust().founder().is_none());
    for m in &acc.send {
        c.accept(dup(m));
    }
    assert_eq!(c.trust().founder(), Some(b_key.id()));

    clear_active();
}

#[wasm_bindgen_test]
async fn creator_bound_passkey_claim_roles() {
    use crate::network::rendezvous::{DiscoveryMode, WebDiscovery};

    let cfg = WebDiscovery {
        mode: DiscoveryMode::Dht,
        pkarr_relays: Some(vec![]),
        ..Default::default()
    };
    let node = Node::bind_with(SecretKey::generate(), &cfg)
        .await
        .expect("bind");

    let a_seed = [151; 32];
    let b_seed = [152; 32];
    let a_key = DeviceKey::from_seed(&a_seed);
    let b_key = DeviceKey::from_seed(&b_seed);

    let activate = |board: riftpipe_core::security::crypto::BoardSecret, auth: Auth| {
        let node = &node;
        async move {
            clear_active();
            let mesh = node.join(board, None, &[]).await.expect("join");
            set_active(GossipTreeSync::new(
                mesh,
                riftpipe_core::sync::Syncer::new(gossip_agent()),
                Rc::new(|_| {}),
                auth,
            ));
            GOSSIP.with(|c| c.borrow().as_ref().unwrap().text.clone())
        }
    };

    // (a) Non-creator joiner on unclaimed creator-bound board.
    let board_a = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding_a = BoardBinding::from_secret(&board_a);
    let auth_a = Auth::load_authoritative(DeviceKey::from_seed(&b_seed), binding_a, false)
        .await
        .unwrap();
    let text_a = activate(board_a, auth_a).await;
    assert_eq!(
        active_claim_ready().unwrap_err().as_string().as_deref(),
        Some(CLAIM_CREATOR_ONLY_ERROR)
    );
    let (_, cred_a) = soft_passkey(11, "localhost");
    assert_eq!(
        lane_trust(text_a, TrustAction::ClaimPasskey(cred_a))
            .await
            .unwrap_err()
            .as_string()
            .as_deref(),
        Some(CLAIM_CREATOR_ONLY_ERROR)
    );

    // (b) Creator on unclaimed creator-bound board.
    let board_b = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding_b = BoardBinding::from_secret(&board_b);
    let auth_b = Auth::load_authoritative(DeviceKey::from_seed(&a_seed), binding_b, false)
        .await
        .unwrap();
    let text_b = activate(board_b, auth_b).await;
    assert_eq!(active_claim_ready(), Ok(true));
    let (_, cred_b) = soft_passkey(12, "localhost");
    assert_eq!(lane_trust(text_b, TrustAction::ClaimPasskey(cred_b.clone())).await, Ok(true));
    GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref().unwrap();
        let a = bs.auth.borrow();
        assert!(a.entries().iter().any(|e| matches!(
            e,
            TrustEntry::BoundGenesis { founder, delegation: None, .. } if *founder == a_key.id()
        )));
        assert!(a.entries().iter().any(|e| matches!(
            e,
            TrustEntry::Passkey { cred, .. } if *cred == cred_b
        )));
    });

    // (c) Delegated browser on unclaimed creator-bound board.
    let board_c = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding_c = BoardBinding::from_secret(&board_c);
    clear_delegation(&binding_c.topic);
    let auth_c = Auth::load_authoritative(DeviceKey::from_seed(&b_seed), binding_c, false)
        .await
        .unwrap();
    let text_c = activate(board_c, auth_c).await;
    let delegation = a_key.delegate_claim(&binding_c.topic, b_key.id(), [7; 16]);
    assert_eq!(accept_claim_delegation(delegation.encode_token()), Ok(true));
    assert_eq!(active_claim_ready(), Ok(true));
    let (_, cred_c) = soft_passkey(13, "localhost");
    assert_eq!(lane_trust(text_c, TrustAction::ClaimPasskey(cred_c.clone())).await, Ok(true));
    GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref().unwrap();
        let a = bs.auth.borrow();
        assert!(a.entries().iter().any(|e| matches!(
            e,
            TrustEntry::BoundGenesis { founder, delegation: Some(d), .. }
                if *founder == b_key.id() && *d == delegation
        )));
        assert!(a.entries().iter().any(|e| matches!(
            e,
            TrustEntry::Passkey { cred, .. } if *cred == cred_c
        )));
    });
    clear_delegation(&binding_c.topic);

    let session = Rc::new(());
    let receive_entries = |binding: BoardBinding, entries: Vec<TrustEntry>| {
        let session = &session;
        async move {
            let auth_rc = GOSSIP.with(|c| c.borrow().as_ref().unwrap().auth.clone());
            let acc = Accepted {
                apply: vec![],
                read_only: vec![],
                drop_sync: vec![],
                send: entries.into_iter().map(MeshMsg::Trust).collect(),
                send_full_state: false,
                auth_changed: false,
            };
            hear(binding, &auth_rc, session, &acc).await;
        }
    };

    // (d) Non-creator Admin on already-claimed creator-bound board.
    let board_d = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding_d = BoardBinding::from_secret(&board_d);
    let auth_d = Auth::load_authoritative(DeviceKey::from_seed(&b_seed), binding_d, false)
        .await
        .unwrap();
    let text_d = activate(board_d, auth_d).await;
    receive_entries(
        binding_d,
        vec![
            a_key.bound_genesis(&binding_d.topic, None),
            a_key.grant(b_key.id(), Role::Admin, Auth::fresh_nonce()),
        ],
    )
    .await;
    assert_eq!(active_claim_ready(), Ok(true));
    let (_, cred_d) = soft_passkey(14, "localhost");
    assert_eq!(lane_trust(text_d, TrustAction::ClaimPasskey(cred_d.clone())).await, Ok(true));
    GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref().unwrap();
        let a = bs.auth.borrow();
        assert_eq!(a.passkeys_for("localhost"), vec![cred_d]);
    });

    // (e) Non-Admin Member on already-claimed creator-bound board.
    let board_e = riftpipe_core::security::crypto::BoardSecret::generate_bound(a_key.id());
    let binding_e = BoardBinding::from_secret(&board_e);
    let auth_e = Auth::load_authoritative(DeviceKey::from_seed(&b_seed), binding_e, false)
        .await
        .unwrap();
    let text_e = activate(board_e, auth_e).await;
    receive_entries(
        binding_e,
        vec![
            a_key.bound_genesis(&binding_e.topic, None),
            a_key.grant(b_key.id(), Role::Member, Auth::fresh_nonce()),
        ],
    )
    .await;
    assert_eq!(active_claim_ready(), Ok(false));
    let (_, cred_e) = soft_passkey(15, "localhost");
    assert_eq!(lane_trust(text_e, TrustAction::ClaimPasskey(cred_e)).await, Ok(false));

    clear_active();
}

#[wasm_bindgen_test]
async fn legacy_v1_board_unchanged_and_no_legacy_migration_for_v2() {
    let store = local_storage().expect("localStorage");
    let prior_secret = crate::security::secrets::get("riftpipe:board_secret");
    let _ = store.remove_item(LEGACY_TRUST_STORE_KEY);

    // Legacy joiner still waits for catch-up before claiming.
    let topic = riftpipe_core::security::crypto::generate_secret();
    let binding = BoardBinding::legacy(topic);
    let session = Rc::new(());
    let sy = Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new(gossip_agent())));
    let au = Rc::new(RefCell::new(
        Auth::load_authoritative(DeviceKey::from_seed(&[161; 32]), binding, false)
            .await
            .unwrap(),
    ));
    let (wake, _) = futures_channel::mpsc::unbounded();
    let mesh = Rc::new(RefCell::new(riftpipe_core::sync::session::MeshSession::new(
        riftpipe_core::sync::session::MeshSessionConfig {
            my_id: [10; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        riftpipe_core::network::reconnect::PeerBook::new(topic),
    )));
    let text = Rc::new(MeshText::new(
        topic,
        sy,
        au,
        mesh,
        Rc::downgrade(&session),
        Rc::new(std::cell::Cell::new(false)),
        Out {
            q: Rc::new(RefCell::new(OutQueue::new())),
            wake,
        },
        Rc::new(|_| {}),
        SessionRebirths::default(),
        true,
        [10; 32],
    ));
    assert!(text.claim_waits_for_catch_up());
    assert_eq!(
        lane_trust(text, TrustAction::Claim)
            .await
            .unwrap_err()
            .as_string()
            .as_deref(),
        Some(CLAIM_SYNCING_ERROR)
    );

    // Legacy trust in localStorage is NOT migrated into a v2 creator-bound board.
    let me_key = DeviceKey::from_seed(&[162; 32]);
    let me_id = me_key.id();
    store_hex_postcard(LEGACY_TRUST_STORE_KEY, &vec![me_key.genesis()]);
    let v2_board = riftpipe_core::security::crypto::BoardSecret::CreatorBound {
        nonce: [42; 32],
        creator: me_id,
    };
    crate::sync::tree_sync::persist_board_secret(&v2_board);
    let loaded = load_trust_entries(&BoardBinding::from_secret(&v2_board), &me_id, true);
    assert!(loaded.is_empty());
    assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_some());

    let _ = store.remove_item(LEGACY_TRUST_STORE_KEY);
    match prior_secret {
        Some(s) => crate::security::secrets::set("riftpipe:board_secret", &s),
        None => crate::security::secrets::remove("riftpipe:board_secret"),
    }
}


