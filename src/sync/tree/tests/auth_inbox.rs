use super::*;

/// Restricted-mode enforcement (`authorize_and_apply`, no network — what the
/// mesh driver calls per incoming message): content is accepted only sealed
/// under an epoch AND signed by an authorized device; unsealed or unsigned
/// writes are dropped, and a revoked device's sealed write is rejected.
#[test]
fn restricted_mode_requires_sealed_authorized_writes() {
    let (mut founder, df, member, dm, revokee, dc) = restricted_board("auth");

    let sealed = member.sign_mesh(lww("state.bin", b"ok")).expect("a wrapped member seals");
    assert!(matches!(sealed, MeshMsg::Sealed(_)));
    founder.authorize_and_apply(sealed, &df);
    assert_eq!(std::fs::read(df.join("state.bin")).unwrap(), b"ok", "sealed authorized write persisted");

    let member_key = DeviceKey::from_seed(&[2u8; 32]);
    let unsealed =
        MeshMsg::SignedSync(member_key.sign_write(postcard::to_allocvec(&lww("unsealed.bin", b"x")).unwrap()));
    founder.authorize_and_apply(unsealed, &df);
    assert!(!df.join("unsealed.bin").exists(), "unsealed write dropped on a restricted board");

    founder.authorize_and_apply(MeshMsg::Sync(lww("unsigned.bin", b"y")), &df);
    assert!(!df.join("unsigned.bin").exists(), "unsigned write dropped on a restricted board");

    let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "revoke rotates the epoch");

    let evil = revokee.sign_mesh(lww("evil.bin", b"z")).expect("still holds epoch 1");
    founder.authorize_and_apply(evil, &df);
    assert!(!df.join("evil.bin").exists(), "a revoked device's sealed write is rejected");

    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Read revocation: after the founder revokes a member, new content is sealed
/// under an epoch the revoked member isn't wrapped into — the remaining member
/// reads it, the revoked one doesn't.
#[test]
fn rotation_blinds_the_revoked_member() {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("rot");
    for m in founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df) {
        let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&m).unwrap()).unwrap();
        member.authorize_and_apply(copy, &dm);
        revokee.authorize_and_apply(m, &dc);
    }

    let after = founder.sign_mesh(lww("after.bin", b"epoch two")).unwrap();
    let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&after).unwrap()).unwrap();
    member.authorize_and_apply(copy, &dm);
    revokee.authorize_and_apply(after, &dc);
    assert_eq!(std::fs::read(dm.join("after.bin")).unwrap(), b"epoch two");
    assert!(!dc.join("after.bin").exists(), "the revoked member can't open epoch 2");

    assert_eq!(member.epoch_held(), Some(2));
    assert_eq!(revokee.epoch_held(), Some(1));
    assert_eq!(revokee.epoch_known(), Some(2));

    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A member that has applied a revoke but not yet the rotation holds its writes
/// (sealing under the old epoch would reach the removed device), then sends
/// them sealed under the new epoch the moment it arrives.
#[test]
fn member_holds_writes_between_revoke_and_rotation() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("gap");
    // The swarm relays every announce: the member learns the revokee's wrap.
    for m in founder.auth_catchup() {
        member.authorize_and_apply(m, &dm);
    }
    std::fs::write(dm.join("gap.bin"), b"held").unwrap();
    let edit = member.local_change(&dm.join("gap.bin"), &dm).expect("a local edit");
    let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
    let (trust, epochs): (Vec<MeshMsg>, Vec<MeshMsg>) = out.into_iter().partition(|m| matches!(m, MeshMsg::Trust(_)));
    for m in trust {
        member.authorize_and_apply(m, &dm);
    }
    assert!(member.sign_local(edit).is_none(), "epoch 1 still wraps the revoked device");
    let mut released = Vec::new();
    for m in epochs {
        released.extend(member.authorize_and_apply(m, &dm).swarm);
    }
    assert!(
        released.iter().any(|m| matches!(m, MeshMsg::Sealed(s) if s.seq == 2)),
        "the held state goes out sealed under epoch 2"
    );
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A hold that lifts without a new key (the revoked device is re-granted
/// before the rotation reaches us) still sends the held writes.
#[test]
fn regrant_lifts_the_hold_and_resends() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("regrant");
    for m in founder.auth_catchup() {
        member.authorize_and_apply(m, &dm);
    }
    std::fs::write(dm.join("held.bin"), b"held").unwrap();
    let edit = member.local_change(&dm.join("held.bin"), &dm).expect("a local edit");
    let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
    let revoke = founder.revoke_device(c_id, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
    member.authorize_and_apply(revoke, &dm);
    assert!(member.sign_local(edit).is_none(), "held: epoch 1 wraps the revoked device");

    let regrant = founder.grant_device(c_id, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
    let out = member.authorize_and_apply(regrant, &dm).swarm;
    assert!(
        out.iter().any(|m| matches!(m, MeshMsg::Sealed(s) if s.seq == 1)),
        "the hold lifted (no new key): held state goes out sealed"
    );
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A tree delete is content, so it is gated like any write: a revoked device's sealed delete
/// is rejected, an unsealed signed delete is rejected, and an authorized member's sealed delete
/// (once it holds the current epoch key) lands.
#[test]
fn restricted_board_gates_deletes() {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("del");
    std::fs::write(df.join("x.bin"), b"v1").unwrap();
    let msg = founder.local_change(&df.join("x.bin"), &df).unwrap();
    let sealed = founder.sign_mesh(msg).unwrap();
    for (p, d) in [(&mut member, &dm), (&mut revokee, &dc)] {
        let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&sealed).unwrap()).unwrap();
        p.authorize_and_apply(copy, d);
    }
    assert!(dm.join("x.bin").exists());
    assert!(dc.join("x.bin").exists());

    // The revokee removes x.bin and seals its delete under epoch 1 while still a member...
    std::fs::remove_file(dc.join("x.bin")).unwrap();
    assert!(revokee.detect_missing(&dc).is_empty());
    let del = revokee.detect_missing(&dc).remove(0);
    let del_bytes = postcard::to_allocvec(&del).unwrap();
    let sealed_old = revokee.sign_mesh(del).expect("still a member: it seals");
    assert!(matches!(&sealed_old, MeshMsg::Sealed(s) if s.seq == 1));

    // ...then is revoked (epoch 2 excludes it).
    let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
    for m in founder.revoke_device(c_id, &df) {
        let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&m).unwrap()).unwrap();
        member.authorize_and_apply(copy, &dm);
        revokee.authorize_and_apply(m, &dc);
    }
    // Post-rotation it can't seal at all: its delete is held, never sent.
    assert!(revokee.sign_mesh(postcard::from_bytes(&del_bytes).unwrap()).is_none(), "held: no epoch-2 key");
    // And the delete it sealed under epoch 1 is rejected on the trust-log author check.
    founder.authorize_and_apply(sealed_old, &df);
    assert!(df.join("x.bin").exists(), "a revoked device's delete never lands");

    // An unsealed signed Delete (no epoch wrapper at all) is rejected too.
    let member_key = DeviceKey::from_seed(&[2u8; 32]);
    let unsealed = MeshMsg::SignedSync(member_key.sign_write(del_bytes));
    founder.authorize_and_apply(unsealed, &df);
    assert!(df.join("x.bin").exists(), "an unsealed signed Delete is rejected on a restricted board");

    // The member removes x.bin; its delete is sealed under epoch 2 and lands.
    std::fs::remove_file(dm.join("x.bin")).unwrap();
    assert!(member.detect_missing(&dm).is_empty());
    let del_m = member.detect_missing(&dm).remove(0);
    let sealed_m = member.sign_local(del_m).expect("the member still holds epoch 2");
    assert!(matches!(&sealed_m, MeshMsg::Sealed(s) if s.seq == 2));
    founder.authorize_and_apply(sealed_m, &df);
    assert!(!df.join("x.bin").exists(), "the member's delete lands");

    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// An open peer (no identity) can't read a restricted board's sealed content:
/// it is dropped, nothing persists.
#[test]
fn keyless_restricted_peer_holds_local_edits_and_warns_once() {
    let mut keyless = restricted_peer(9);
    assert!(keyless.sign_local(lww("a.bin", b"1")).is_none(), "no key: nothing goes out");
    assert!(keyless.warned_keyless, "the held edit is reported");
    assert!(keyless.sign_local(lww("b.bin", b"2")).is_none());
}

fn request_from(seed: &[u8; 32], name: &str) -> MeshMsg {
    MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(seed), name))
}

/// Request-to-join on the native peer: the joiner's signed request lands in the
/// founder's list (once per device), and `approve_request` grants it AND wraps
/// the current epoch to it, so the joiner can read.
/// A wrapped member whose auth catch-up got lost keeps asking: the founder
/// re-sends its trust log + the current epoch (once per `AUTH_RESEND_MIN_MS`),
/// and the member can read again.
#[test]
fn a_wrapped_members_repeated_request_draws_the_auth_state_again() {
    let (df, dj) = (dir("resend-f"), dir("resend-j"));
    let mut founder = founder_peer();
    let joiner = restricted_peer(5);
    let jid = joiner.device_id().unwrap();
    founder.authorize_and_apply(joiner.read_request().unwrap(), &df);
    founder.approve_request(jid, &df);

    // The member never got the approval nor the wrap.
    let mut lost = restricted_peer(5);
    let out = founder.authorize_and_apply(lost.read_request().unwrap(), &df);
    assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "trust log re-sent");
    assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "current epoch re-sent");
    for m in out.swarm {
        lost.authorize_and_apply(m, &dj);
    }
    assert_eq!(lost.epoch_held(), Some(1), "the member reads again");

    let again = founder.authorize_and_apply(restricted_peer(5).read_request().unwrap(), &df);
    assert!(again.swarm.is_empty(), "rate-limited: nothing within the window");
    for d in [&df, &dj] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn a_join_request_lands_in_the_inbox_and_approve_wraps_it_in() {
    let (df, dj) = (dir("inbox-f"), dir("inbox-j"));
    let mut founder = founder_peer();
    let mut joiner = restricted_peer(5);
    joiner.set_request_name("Bob");
    let jid = joiner.device_id().unwrap();

    founder.authorize_and_apply(joiner.read_request().expect("a keyless joiner asks"), &df);
    assert_eq!(founder.pending_requests().len(), 1);
    assert_eq!(founder.pending_requests()[0].request.name, "Bob");
    founder.authorize_and_apply(joiner.read_request().unwrap(), &df);
    assert_eq!(founder.pending_requests().len(), 1, "a repeated request keeps one entry");

    for m in founder.auth_catchup() {
        joiner.authorize_and_apply(m, &dj);
    }
    assert_eq!(joiner.epoch_held(), None, "not approved yet: no read key");

    let out = founder.approve_request(jid, &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "approve grants");
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "approve wraps the current epoch");
    assert!(founder.pending_requests().is_empty(), "a granted device leaves the list");
    assert!(founder.members().contains(&(jid, Role::Member)));

    for m in out {
        joiner.authorize_and_apply(m, &dj);
    }
    assert_eq!(joiner.epoch_held(), Some(1), "the approved joiner holds the read key");
    for d in [&df, &dj] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Forged requests, our own request, and requests from already-authorized
/// devices never enter the list; a grant by id clears a waiting entry.
#[test]
fn bad_or_already_authorized_requests_stay_out() {
    let df = dir("inbox-bad");
    let mut founder = founder_peer();

    let mut forged = JoinRequest::create(&DeviceKey::from_seed(&[5u8; 32]), "Mallory");
    forged.sig[0] ^= 1;
    founder.authorize_and_apply(MeshMsg::Request(forged), &df);

    let own = founder.my_request().unwrap().clone();
    founder.authorize_and_apply(MeshMsg::Request(own), &df);

    founder.grant_device(DeviceKey::from_seed(&[6u8; 32]).id(), &df);
    founder.authorize_and_apply(request_from(&[6u8; 32], "granted"), &df);
    assert!(founder.pending_requests().is_empty());

    founder.authorize_and_apply(request_from(&[7u8; 32], "later granted"), &df);
    assert_eq!(founder.pending_requests().len(), 1);
    founder.grant_device(DeviceKey::from_seed(&[7u8; 32]).id(), &df);
    assert!(founder.pending_requests().is_empty(), "grant by id clears the waiting entry");
    std::fs::remove_dir_all(&df).ok();
}

#[test]
fn approve_without_a_pending_request_is_ignored() {
    let df = dir("approve-none");
    let mut founder = founder_peer();
    assert!(founder.approve_request([9u8; 32], &df).is_empty());
    assert_eq!(founder.members().len(), 1, "only the founder");
    std::fs::remove_dir_all(&df).ok();
}

/// A Member keeps the request list too (and shows it), but can't approve:
/// approve refuses up front instead of announcing an approval that fails.
#[test]
fn approve_on_a_non_admin_peer_is_refused() {
    let (df, dm) = (dir("approve-member-f"), dir("approve-member-m"));
    let mut founder = founder_peer();
    let mut member = restricted_peer(5);
    let mid = member.device_id().unwrap();
    founder.authorize_and_apply(member.read_request().unwrap(), &df);
    for m in founder.auth_catchup().into_iter().chain(founder.approve_request(mid, &df)) {
        member.authorize_and_apply(m, &dm);
    }
    assert_eq!(member.members().len(), 2, "the member knows both devices");

    member.authorize_and_apply(request_from(&[8u8; 32], "Carol"), &dm);
    assert_eq!(member.pending_requests().len(), 1, "a Member sees the request");
    let carol = DeviceKey::from_seed(&[8u8; 32]).id();
    assert!(member.approve_request(carol, &dm).is_empty());
    assert_eq!(member.members().len(), 2, "nothing granted");
    assert_eq!(member.pending_requests().len(), 1, "the request stays for an Admin");
    for d in [&df, &dm] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn inbox_is_capped() {
    let df = dir("inbox-cap");
    let mut founder = founder_peer();
    for i in 0..REQUEST_INBOX_CAP + 5 {
        let mut s = [0u8; 32];
        s[0] = i as u8;
        s[1] = 0xAA;
        founder.authorize_and_apply(request_from(&s, "x"), &df);
    }
    assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
    assert!(founder.warned_inbox_full);
    std::fs::remove_dir_all(&df).ok();
}

/// The safety-code hijack: fill the list, let the victim's request drop, then
/// re-sign a listed entry so its code matches the victim's. A full list refuses
/// the re-sign, and once anything was dropped the state reports
/// `inboxOverflow`, which makes approve-by-code refuse (approve by id still works).
#[test]
fn a_full_inbox_refuses_renames_and_disables_approve_by_code() {
    use crate::sync::control::resolve_approve_target;
    let df = dir("inbox-overflow");
    let mut founder = founder_peer();
    let seed = |i: usize| {
        let mut s = [0u8; 32];
        s[0] = i as u8;
        s[1] = 0xBB;
        s
    };
    for i in 0..REQUEST_INBOX_CAP {
        founder.authorize_and_apply(request_from(&seed(i), "junk"), &df);
    }
    assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
    assert_eq!(founder.auth_state_json().unwrap()["inboxOverflow"], false, "full, but nothing dropped yet");

    founder.authorize_and_apply(request_from(&seed(0), "renamed"), &df);
    assert_eq!(founder.pending_requests()[0].request.name, "junk", "a full list refuses re-signs");

    founder.authorize_and_apply(request_from(&[0xEEu8; 32], "victim"), &df);
    assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP, "the new request is dropped");
    let state = founder.auth_state_json().unwrap();
    assert_eq!(state["inboxOverflow"], true);

    let listed = &founder.pending_requests()[3];
    let code = listed.safety.clone();
    assert_eq!(code, listed.request.safety_code(), "the cached code is the real one");
    let listed = &listed.request;
    let err = resolve_approve_target(Some(&state), &code).unwrap_err();
    assert!(err.contains("overflowed"), "{err}");
    let by_id = resolve_approve_target(Some(&state), &hex32(&listed.device_id)).unwrap();
    assert_eq!(by_id.0, listed.device_id, "approve by device id still works");

    // Sticky: freeing a slot doesn't make codes trustworthy again.
    let first = founder.pending_requests()[0].request.device_id;
    founder.approve_request(first, &df);
    assert_eq!(founder.auth_state_json().unwrap()["inboxOverflow"], true);
    std::fs::remove_dir_all(&df).ok();
}

#[test]
fn a_renamed_request_replaces_the_old_one() {
    let df = dir("inbox-rename");
    let mut founder = founder_peer();
    founder.authorize_and_apply(request_from(&[5u8; 32], "A"), &df);
    founder.authorize_and_apply(request_from(&[5u8; 32], "B"), &df);
    assert_eq!(founder.pending_requests().len(), 1);
    assert_eq!(founder.pending_requests()[0].request.name, "B");
    std::fs::remove_dir_all(&df).ok();
}

/// Granted by id before an Admin knew our wrap key: the Trust entry that
/// authorizes us makes us re-announce our request, so the Admin can wrap us in.
#[test]
fn being_granted_prompts_a_keyless_device_to_re_announce() {
    let (df, dj) = (dir("regrant-f"), dir("regrant-j"));
    let mut founder = founder_peer();
    let mut joiner = restricted_peer(5);
    for m in founder.auth_catchup() {
        joiner.authorize_and_apply(m, &dj);
    }
    let jid = joiner.device_id().unwrap();
    let trust = founder.grant_device(jid, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
    let out = joiner.authorize_and_apply(trust, &dj);
    assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Request(_))), "the newly authorized device re-announces");
    for d in [&df, &dj] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn auth_state_json_reports_members_requests_and_my_request() {
    let df = dir("state-json");
    let mut founder = founder_peer();
    let mut joiner = restricted_peer(5);
    joiner.set_request_name("Bob");
    let req = joiner.my_request().unwrap().clone();
    founder.authorize_and_apply(MeshMsg::Request(req.clone()), &df);

    let f = founder.auth_state_json().unwrap();
    assert_eq!(f["role"], "admin");
    assert_eq!(f["epoch"], 1);
    assert_eq!(f["canRead"], true);
    assert_eq!(f["requests"][0]["safety"], req.safety_code());
    assert_eq!(f["requests"][0]["name"], "Bob");
    assert_eq!(f["members"][0]["founder"], true);
    assert_eq!(f["members"][0]["me"], true);
    assert!(f["myRequest"].is_null(), "an authorized device isn't asking");
    assert_eq!(f["access"], "restricted");
    assert_eq!(f["canWrite"], true);

    let j = joiner.auth_state_json().unwrap();
    assert!(j["role"].is_null());
    assert_eq!(j["canWrite"], false);
    assert_eq!(j["myRequest"]["name"], "Bob");
    assert_eq!(j["myRequest"]["safety"], req.safety_code());
    assert_eq!(j["canRead"], false);

    assert!(TreePeer::new().auth_state_json().is_none());
    std::fs::remove_dir_all(&df).ok();
}

/// `write_block`: an open board's peer and an approved founder send; a restricted joiner
/// waiting for approval, a link viewer, and a member without the epoch key don't.
#[test]
fn write_block_names_why_local_edits_are_held() {
    assert_eq!(TreePeer::new().write_block(), None, "open board, no identity");
    assert_eq!(founder_peer().write_block(), None, "the founder holds epoch 1");
    assert_eq!(restricted_peer(5).write_block(), Some("not-approved"));

    let dl = dir("write-block-viewer");
    let founder = viewer_founder();
    let mut l = TreePeer::new();
    l.set_board(BoardBinding::legacy(BOARD));
    for m in founder.auth_catchup() {
        l.authorize_and_apply(m, &dl);
    }
    assert_eq!(l.mode(), AccessMode::LinkViewer);
    assert_eq!(l.write_block(), Some("view-only"));

    // Granted in the trust log, but nobody wrapped the epoch key to it yet.
    let k = DeviceKey::from_seed(&[1u8; 32]);
    let mut m = restricted_peer(2);
    m.add_trust(k.genesis());
    m.add_trust(k.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
    assert_eq!(m.write_block(), Some("no-key"));
    std::fs::remove_dir_all(&dl).ok();
}

/// Pins `.riftpipe-auth.json`'s exact keys (top level, members, requests,
/// myRequest), so no key material — `enc_pub`, a seed, a wrapped key — can
/// slip into the machine-local snapshot unnoticed.
#[test]
fn auth_state_json_has_exactly_the_documented_keys() {
    fn keys(v: &serde_json::Value) -> Vec<&str> {
        let mut k: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        k.sort_unstable();
        k
    }
    let df = dir("state-keys");
    let mut founder = founder_peer();
    let mut joiner = restricted_peer(5);
    joiner.set_request_name("Bob");
    founder.authorize_and_apply(joiner.read_request().unwrap(), &df);

    let f = founder.auth_state_json().unwrap();
    assert_eq!(
        keys(&f),
        [
            "access",
            "canRead",
            "canWrite",
            "device",
            "epoch",
            "founder",
            "inboxOverflow",
            "members",
            "myRequest",
            "requests",
            "restricted",
            "role",
            "server",
            "version"
        ]
    );
    assert_eq!(keys(&f["members"][0]), ["device", "founder", "me", "role"]);
    assert_eq!(keys(&f["requests"][0]), ["device", "name", "safety"]);
    let j = joiner.auth_state_json().unwrap();
    assert_eq!(keys(&j), keys(&f));
    assert_eq!(keys(&j["myRequest"]), ["name", "safety"]);
    std::fs::remove_dir_all(&df).ok();
}

#[test]
fn request_name_is_cleaned() {
    let mut p = restricted_peer(5);
    p.set_request_name("  Bob\u{7} ");
    let req = p.my_request().unwrap();
    assert_eq!(req.name, "Bob?");
    assert!(req.verify(), "re-signed over the cleaned name");
}

/// The safety code hashes the signed name while Admins see the cleaned one,
/// so only requests whose signed name is already canonical (and small) get in:
/// no invisible suffix to grind a chosen code with, no megabyte names held.
#[test]
fn requests_with_non_canonical_names_stay_out() {
    let df = dir("inbox-canon");
    let mut founder = founder_peer();
    let huge = "x".repeat(1_000_000);
    for (i, name) in ["Bob ", "Bob\u{3000}", "Bob\u{200B}", "Bob\u{202E}", "\u{7}Bob", huge.as_str()]
        .into_iter()
        .enumerate()
    {
        founder.authorize_and_apply(request_from(&[20 + i as u8; 32], name), &df);
    }
    assert!(founder.pending_requests().is_empty());
    assert!(founder.warned_bad_name);

    founder.authorize_and_apply(request_from(&[30u8; 32], ""), &df);
    founder.authorize_and_apply(request_from(&[31u8; 32], "Bob"), &df);
    assert_eq!(founder.pending_requests().len(), 2, "browser (\"\") and cleaned CLI names get in");
    std::fs::remove_dir_all(&df).ok();
}
