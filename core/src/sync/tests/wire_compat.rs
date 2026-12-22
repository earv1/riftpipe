use crate::file_types::record::Field;
use crate::sync::wire::{Origin, Vv};
use crate::sync::*;

/// Postcard encodes an enum as a varint of its variant index, so the FIRST
/// byte of every encoded `SyncMsg` is its wire index (all twelve fit in one
/// varint byte). Deployed peers already speak indexes 0–3 — this pins the
/// full table so a reorder/insertion fails loudly, not on live browsers.
#[test]
fn variant_indexes_are_pinned() {
    let cases: Vec<(SyncMsg, u8)> = vec![
        (SyncMsg::Hello { versions: vec![], lww_versions: vec![] }, 0),
        (SyncMsg::TextDelta { path: "p".into(), ops: vec![], vv: vec![], origin: None }, 1),
        (SyncMsg::Resync { path: "p".into() }, 2),
        (SyncMsg::Lww { path: "p".into(), version: 1, bytes: vec![] }, 3),
        (SyncMsg::StratAdvert { path: "p".into(), sv: vec![], reply: true }, 4),
        (SyncMsg::StratDelta { path: "p".into(), bytes: vec![] }, 5),
        (SyncMsg::Version { proto: 1 }, 6),
        (SyncMsg::StratDelete { path: "p".into(), ids: vec![1], seen: vec![] }, 7),
        (SyncMsg::Delete { path: "p".into(), ids: vec![1], seen: vec![], origin: None, vv: vec![], version: 0 }, 8),
        (SyncMsg::Restore { path: "p".into(), ids: vec![1] }, 9),
        (SyncMsg::WalFrames { path: "p".into(), frames: vec![] }, 10),
        (SyncMsg::Record { path: "p".into(), fields: vec![] }, 11),
        (SyncMsg::StateDigest { digest: [0u8; 32] }, 12),
        (SyncMsg::ResyncRequest, 13),
        (
            SyncMsg::ScopedHello {
                inbound: WirePathFilter::All,
                versions: vec![],
                lww_versions: vec![],
            },
            14,
        ),
    ];
    for (msg, index) in cases {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert_eq!(bytes[0], index, "variant index moved — deployed peers would misdecode");
    }
}

/// An old peer (built before the strategy channel) decodes the appended
/// variants as an ERROR, not as garbage — and every driver skips messages
/// that fail to decode, so mixed-version meshes stay safe.
#[test]
fn legacy_decoder_rejects_appended_variants_cleanly() {
    /// The wire enum exactly as deployed peers know it.
    #[derive(serde::Deserialize)]
    enum LegacySyncMsg {
        #[allow(dead_code)]
        Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
        #[allow(dead_code)]
        TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
        #[allow(dead_code)]
        Resync { path: String },
        #[allow(dead_code)]
        Lww { path: String, version: u64, bytes: Vec<u8> },
    }

    let advert = SyncMsg::StratAdvert { path: "a.bin".into(), sv: vec![1, 2], reply: true };
    let delta = SyncMsg::StratDelta { path: "a.bin".into(), bytes: vec![3] };
    let del = SyncMsg::StratDelete { path: "a.bin".into(), ids: vec![9], seen: vec![[7u8; 32]] };
    for msg in [advert, delta, del] {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert!(
            postcard::from_bytes::<LegacySyncMsg>(&bytes).is_err(),
            "legacy peers must reject (and thus skip) strategy-channel messages",
        );
    }
    // And a legacy-shaped message still round-trips through the new enum.
    let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
    assert!(matches!(
        postcard::from_bytes::<SyncMsg>(&hello),
        Ok(SyncMsg::Hello { .. })
    ));
}

/// `StratDelete` round-trips its fields (path, ids, seen).
#[test]
fn strat_delete_round_trips() {
    let msg = SyncMsg::StratDelete {
        path: "d/x.bin".into(),
        ids: vec![u64::MAX, 3],
        seen: vec![[1; 32], [2; 32]],
    };
    let bytes = postcard::to_allocvec(&msg).unwrap();
    match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
        SyncMsg::StratDelete { path, ids, seen } => {
            assert_eq!(path, "d/x.bin");
            assert_eq!(ids, vec![u64::MAX, 3]);
            assert_eq!(seen, vec![[1; 32], [2; 32]]);
        }
        _ => panic!("expected StratDelete"),
    }
}

/// A v5 peer (built before tree/mesh deletes) decodes `Delete`/`Restore` as an
/// ERROR, not as garbage, so it skips them and keeps the deleted file instead of
/// misreading the bytes as something else; `Hello` still decodes fine.
#[test]
fn v5_peers_skip_tree_deletes() {
    /// The wire enum exactly as a v5 peer knows it (indexes 0–7).
    #[derive(serde::Deserialize)]
    enum LegacyV5SyncMsg {
        #[allow(dead_code)]
        Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
        #[allow(dead_code)]
        TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
        #[allow(dead_code)]
        Resync { path: String },
        #[allow(dead_code)]
        Lww { path: String, version: u64, bytes: Vec<u8> },
        #[allow(dead_code)]
        StratAdvert { path: String, sv: Vec<u8>, reply: bool },
        #[allow(dead_code)]
        StratDelta { path: String, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { proto: u32 },
        #[allow(dead_code)]
        StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
    }

    let del = SyncMsg::Delete {
        path: "p".into(),
        ids: vec![1],
        seen: vec![],
        origin: None,
        vv: vec![],
        version: 0,
    };
    let restore = SyncMsg::Restore { path: "p".into(), ids: vec![1] };
    for msg in [del, restore] {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert!(
            postcard::from_bytes::<LegacyV5SyncMsg>(&bytes).is_err(),
            "a v5 peer must reject (and thus skip) tree/mesh deletes",
        );
    }
    let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
    assert!(postcard::from_bytes::<LegacyV5SyncMsg>(&hello).is_ok());
}

/// A v6 peer (built before the tree-dialect WAL) decodes `WalFrames` as an ERROR, not as
/// garbage, so it skips WAL appends; `Hello` still decodes fine.
#[test]
fn v6_peers_skip_wal_frames() {
    /// The wire enum exactly as a v6 peer knows it (indexes 0–9).
    #[derive(serde::Deserialize)]
    enum LegacyV6SyncMsg {
        #[allow(dead_code)]
        Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
        #[allow(dead_code)]
        TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
        #[allow(dead_code)]
        Resync { path: String },
        #[allow(dead_code)]
        Lww { path: String, version: u64, bytes: Vec<u8> },
        #[allow(dead_code)]
        StratAdvert { path: String, sv: Vec<u8>, reply: bool },
        #[allow(dead_code)]
        StratDelta { path: String, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { proto: u32 },
        #[allow(dead_code)]
        StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Delete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]>, origin: Origin, vv: Vv, version: u64 },
        #[allow(dead_code)]
        Restore { path: String, ids: Vec<u64> },
    }

    let frames = SyncMsg::WalFrames {
        path: "log.wal".into(),
        frames: vec![crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: b"x".to_vec() }],
    };
    let bytes = postcard::to_allocvec(&frames).unwrap();
    assert!(
        postcard::from_bytes::<LegacyV6SyncMsg>(&bytes).is_err(),
        "a v6 peer must reject (and thus skip) WAL frames",
    );
    let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
    assert!(postcard::from_bytes::<LegacyV6SyncMsg>(&hello).is_ok());
}

/// A v7 peer built before rows as documents decodes `Record` as an ERROR, not as garbage, so
/// it skips row merges; `Hello` still decodes fine.
#[test]
fn v7_peers_skip_records() {
    /// The wire enum exactly as a pre-rows v7 peer knows it (indexes 0–10).
    #[derive(serde::Deserialize)]
    enum LegacyV7SyncMsg {
        #[allow(dead_code)]
        Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
        #[allow(dead_code)]
        TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
        #[allow(dead_code)]
        Resync { path: String },
        #[allow(dead_code)]
        Lww { path: String, version: u64, bytes: Vec<u8> },
        #[allow(dead_code)]
        StratAdvert { path: String, sv: Vec<u8>, reply: bool },
        #[allow(dead_code)]
        StratDelta { path: String, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { proto: u32 },
        #[allow(dead_code)]
        StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Delete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]>, origin: Origin, vv: Vv, version: u64 },
        #[allow(dead_code)]
        Restore { path: String, ids: Vec<u64> },
        #[allow(dead_code)]
        WalFrames { path: String, frames: Vec<crate::file_types::wal::Frame> },
    }

    let rec = SyncMsg::Record {
        path: "t/r1/row.toml".into(),
        fields: vec![("k".into(), Field { value: Some("v".into()), version: 3 })],
    };
    let bytes = postcard::to_allocvec(&rec).unwrap();
    assert!(
        postcard::from_bytes::<LegacyV7SyncMsg>(&bytes).is_err(),
        "a pre-rows peer must reject (and thus skip) records",
    );
    let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
    assert!(postcard::from_bytes::<LegacyV7SyncMsg>(&hello).is_ok());
}

/// `WalFrames` round-trips its path and frames.
#[test]
fn wal_frames_round_trip() {
    let frame = crate::file_types::wal::Frame { writer: "w".into(), seq: 1, deps: vec![("v".into(), 0)], payload: b"x".to_vec() };
    let msg = SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame.clone()] };
    let bytes = postcard::to_allocvec(&msg).unwrap();
    match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
        SyncMsg::WalFrames { path, frames } => {
            assert_eq!(path, "log.wal");
            assert_eq!(frames, vec![frame]);
        }
        _ => panic!("expected WalFrames"),
    }
}

/// A WAL `Frame`'s postcard layout is wire format: field order and types are pinned.
#[test]
fn wal_frame_layout_is_pinned() {
    let frame = crate::file_types::wal::Frame { writer: "w".into(), seq: 1, deps: vec![("v".into(), 0)], payload: b"x".to_vec() };
    assert_eq!(
        postcard::to_allocvec(&frame).unwrap(),
        vec![0x01, 0x77, 0x01, 0x01, 0x01, 0x76, 0x00, 0x01, 0x78],
    );
}

/// `Delete` and `Restore` round-trip every field.
#[test]
fn tree_delete_round_trips() {
    let msg = SyncMsg::Delete {
        path: "d/x.bin".into(),
        ids: vec![u64::MAX, 3],
        seen: vec![[1; 32]],
        origin: Some(("a".into(), 0)),
        vv: vec![("a".into(), 3)],
        version: 7,
    };
    let bytes = postcard::to_allocvec(&msg).unwrap();
    match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
        SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
            assert_eq!(path, "d/x.bin");
            assert_eq!(ids, vec![u64::MAX, 3]);
            assert_eq!(seen, vec![[1; 32]]);
            assert_eq!(origin, Some(("a".into(), 0)));
            assert_eq!(vv, vec![("a".into(), 3)]);
            assert_eq!(version, 7);
        }
        _ => panic!("expected Delete"),
    }

    let restore = SyncMsg::Restore { path: "d/x.bin".into(), ids: vec![u64::MAX, 3] };
    let bytes = postcard::to_allocvec(&restore).unwrap();
    match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
        SyncMsg::Restore { path, ids } => {
            assert_eq!(path, "d/x.bin");
            assert_eq!(ids, vec![u64::MAX, 3]);
        }
        _ => panic!("expected Restore"),
    }
}

/// Pin `MeshMsg`'s variant indexes too (Sync=0, Presence=1, Chunk=2) and
/// prove a pre-chunking peer skips `Chunk` frames cleanly — that's what
/// lets deployed browser tabs coexist with chunking peers, no reload.
#[test]
fn mesh_msg_indexes_pinned_and_legacy_peers_skip_chunks() {
    use crate::security::identity::{DeviceKey, SignedWrite};
    let k = DeviceKey::from_seed(&[5u8; 32]);
    let cases: Vec<(MeshMsg, u8)> = vec![
        (MeshMsg::Sync(SyncMsg::Resync { path: "p".into() }), 0),
        (MeshMsg::Presence { id: [0; 32], neighbors: vec![] }, 1),
        (MeshMsg::Chunk { id: 1, index: 0, total: 2, bytes: vec![9] }, 2),
        (MeshMsg::Version { id: [0; 32], proto: 1 }, 3),
        (MeshMsg::Trust(k.genesis()), 4),
        (MeshMsg::SignedSync(SignedWrite { author: [0; 32], sig: vec![], payload: vec![] }), 5),
        (MeshMsg::Request(crate::security::onboard::JoinRequest::create(&k, "x")), 6),
        (MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![])), 7),
        (MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![] }), 8),
        (MeshMsg::AuthComplete { id: [0; 32], founder: None }, 9),
        (MeshMsg::AuthCompleteRequest, 10),
        (MeshMsg::ClaimDelegation(k.delegate_claim(&[1; 32], [2; 32], [3; 16])), 11),
    ];
    for (msg, index) in cases {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert_eq!(bytes[0], index, "MeshMsg variant index moved");
    }

    /// The mesh wire enum exactly as pre-chunking peers know it.
    #[derive(serde::Deserialize)]
    enum LegacyMeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
    }
    let chunk = MeshMsg::Chunk { id: 7, index: 0, total: 1, bytes: vec![1, 2] };
    let version = MeshMsg::Version { id: [1; 32], proto: 1 };
    let trust = MeshMsg::Trust(k.genesis());
    let signed = MeshMsg::SignedSync(SignedWrite { author: [1; 32], sig: vec![1], payload: vec![2] });
    for msg in [chunk, version, trust, signed] {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert!(
            postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(),
            "legacy peers must reject (and thus skip) post-v0 frames",
        );
    }
}

/// A v3 peer (device-linking auth, no epoch support) rejects the APPENDED
/// `Epoch`/`Sealed` variants and skips them, rather than misdecoding.
#[test]
fn v3_peers_skip_epoch_and_sealed() {
    use crate::security::identity::{DeviceKey, SignedWrite};
    let k = DeviceKey::from_seed(&[6u8; 32]);

    /// The mesh wire enum exactly as v3 peers know it.
    #[derive(serde::Deserialize)]
    enum LegacyV3MeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(crate::security::identity::TrustEntry),
        #[allow(dead_code)]
        SignedSync(SignedWrite),
        #[allow(dead_code)]
        Request(crate::security::onboard::JoinRequest),
    }

    let epoch = MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![]));
    let sealed = MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![1] });
    for msg in [epoch, sealed] {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert!(
            postcard::from_bytes::<LegacyV3MeshMsg>(&bytes).is_err(),
            "v3 peers must reject (and thus skip) epoch-sealed frames",
        );
    }
}

/// Protocol v5: two APPENDED `TrustEntry` variants (`Passkey`, `PasskeyLink`).
/// Pin their postcard discriminants, and prove a v4 peer — which doesn't know
/// about either — fails to decode (and thus skips) a `Trust` frame carrying one.
#[test]
fn trust_entry_indexes_pinned_and_v4_peers_skip_passkey_entries() {
    use crate::security::identity::{DeviceKey, Role, TrustEntry};
    use crate::security::passkey::{PasskeyAssertion, PasskeyCredential, ALG_ES256};
    let k = DeviceKey::from_seed(&[7u8; 32]);
    let cred =
        PasskeyCredential { id: vec![1; 16], alg: ALG_ES256, public_key: vec![4; 65], rp_id: "localhost".into() };
    let link = TrustEntry::PasskeyLink {
        device: [2; 32],
        cred_id: vec![1; 16],
        nonce: [3; 16],
        assertion: PasskeyAssertion {
            authenticator_data: vec![0; 37],
            client_data_json: b"{}".to_vec(),
            signature: vec![1],
        },
    };

    let cases: Vec<(TrustEntry, u8)> = vec![
        (k.genesis(), 0),
        (k.grant([1; 32], Role::Member, [0; 16]), 1),
        (k.revoke([1; 32], [0; 16]), 2),
        (k.register_passkey(cred.clone(), Role::Admin, [0; 16]), 3),
        (link.clone(), 4),
    ];
    for (e, index) in cases {
        assert_eq!(postcard::to_allocvec(&e).unwrap()[0], index, "TrustEntry variant index moved");
        let bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
        assert_eq!(&bytes[..2], [4, index], "MeshMsg::Trust(..) wire prefix moved");
    }

    /// The `TrustEntry` enum exactly as v4 peers know it (no Passkey/PasskeyLink).
    #[derive(serde::Deserialize)]
    enum LegacyV4TrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
    }

    /// The mesh wire enum exactly as v4 peers know it.
    #[derive(serde::Deserialize)]
    enum LegacyV4MeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(LegacyV4TrustEntry),
    }

    let reg = k.register_passkey(cred, Role::Admin, [0; 16]);
    for e in [reg, link] {
        let bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
        assert!(
            postcard::from_bytes::<LegacyV4MeshMsg>(&bytes).is_err(),
            "v4 peers must reject (and thus skip) passkey entries",
        );
    }

    // Sanity check: the legacy enum matches on an entry it does know.
    let bytes = postcard::to_allocvec(&MeshMsg::Trust(k.genesis())).unwrap();
    assert!(postcard::from_bytes::<LegacyV4MeshMsg>(&bytes).is_ok());
}

/// Protocol v7: one APPENDED `TrustEntry` variant (`Access`), carried in
/// `MeshMsg::Trust`. Pin its postcard discriminant and `AccessMode`'s, and prove a v6
/// peer — which doesn't know about `Access` — fails to decode (and thus skips) a
/// `Trust` frame carrying one.
#[test]
fn access_entry_and_mode_indexes_pinned_and_v6_peers_skip_them() {
    use crate::security::epoch::AccessMode;
    use crate::security::identity::{DeviceKey, Role};
    use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

    assert_eq!(postcard::to_allocvec(&AccessMode::LinkEditor).unwrap(), vec![0]);
    assert_eq!(postcard::to_allocvec(&AccessMode::LinkViewer).unwrap(), vec![1]);
    assert_eq!(postcard::to_allocvec(&AccessMode::Restricted).unwrap(), vec![2]);

    let k = DeviceKey::from_seed(&[7u8; 32]);
    let access = k.set_access(AccessMode::LinkViewer, 1, [0; 16]);
    let bytes = postcard::to_allocvec(&access).unwrap();
    assert_eq!(bytes[0], 5, "TrustEntry::Access variant index moved");
    let mesh_bytes = postcard::to_allocvec(&MeshMsg::Trust(access)).unwrap();
    assert_eq!(&mesh_bytes[..2], [4, 5], "MeshMsg::Trust(Access) wire prefix moved");

    /// The `TrustEntry` enum exactly as v6 peers know it (no Access).
    #[derive(serde::Deserialize)]
    enum LegacyV6TrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
    }

    assert!(postcard::from_bytes::<LegacyV6TrustEntry>(&bytes).is_err(), "v6 peers must skip Access entries");

    // Sanity check: the legacy enum matches on an entry it does know.
    let genesis_bytes = postcard::to_allocvec(&k.genesis()).unwrap();
    assert!(postcard::from_bytes::<LegacyV6TrustEntry>(&genesis_bytes).is_ok());
}

/// `MeshMsg::AuthComplete` (index 9, pinned above) is APPENDED: a peer built before it
/// fails to decode the frame, and every driver skips a frame that won't decode, so an
/// older peer ignores it (and, never sending it, counts for a joiner's claim only as the
/// link's host). The same goes for `MeshMsg::AuthCompleteRequest` (index 10), which
/// such a peer never answers.
#[test]
fn peers_before_auth_complete_skip_it() {
    use crate::security::identity::{DeviceKey, SignedWrite};

    /// The mesh wire enum exactly as peers before `AuthComplete` know it.
    #[derive(serde::Deserialize)]
    enum LegacyMeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(crate::security::identity::TrustEntry),
        #[allow(dead_code)]
        SignedSync(SignedWrite),
        #[allow(dead_code)]
        Request(crate::security::onboard::JoinRequest),
        #[allow(dead_code)]
        Epoch(crate::security::epoch::EpochAnnounce),
        #[allow(dead_code)]
        Sealed(crate::security::epoch::SealedMsg),
    }

    let k = DeviceKey::from_seed(&[8u8; 32]);
    for founder in [None, Some(k.id())] {
        let bytes = postcard::to_allocvec(&MeshMsg::AuthComplete { id: [1; 32], founder }).unwrap();
        assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(), "older peers must skip AuthComplete");
        assert!(MeshAssembler::new().feed(&bytes).is_some(), "a current peer reads it");
    }
    let bytes = postcard::to_allocvec(&MeshMsg::AuthCompleteRequest).unwrap();
    assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(), "older peers must skip AuthCompleteRequest");
    assert!(MeshAssembler::new().feed(&bytes).is_some(), "a current peer reads it");
    // Sanity check: the legacy enum reads a frame it does know.
    let bytes = postcard::to_allocvec(&MeshMsg::Trust(k.genesis())).unwrap();
    assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_ok());
}

/// Protocol v8: APPENDED `TrustEntry::BoundGenesis` (index 6) and `MeshMsg::ClaimDelegation`
/// (index 11). Pin their discriminants and prove a v7 peer skips them cleanly while still
/// decoding all v7 frames on legacy boards.
#[test]
fn v8_bound_genesis_and_claim_delegation_pinned_and_v7_peers_skip_them() {
    use crate::security::epoch::AccessMode;
    use crate::security::identity::{DeviceKey, Role};
    use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

    let creator = DeviceKey::from_seed(&[9u8; 32]);
    let delegate = DeviceKey::from_seed(&[10u8; 32]);
    let topic = [0xab; 32];
    let delegation = creator.delegate_claim(&topic, delegate.id(), [7; 16]);
    let bound_genesis = delegate.bound_genesis(&topic, Some(delegation.clone()));

    let bound_genesis_bytes = postcard::to_allocvec(&bound_genesis).unwrap();
    assert_eq!(bound_genesis_bytes[0], 6, "TrustEntry::BoundGenesis variant index moved");
    let mesh_bound_genesis_bytes = postcard::to_allocvec(&MeshMsg::Trust(bound_genesis)).unwrap();
    assert_eq!(&mesh_bound_genesis_bytes[..2], [4, 6], "MeshMsg::Trust(BoundGenesis) wire prefix moved");

    let mesh_delegation_bytes = postcard::to_allocvec(&MeshMsg::ClaimDelegation(delegation)).unwrap();
    assert_eq!(mesh_delegation_bytes[0], 11, "MeshMsg::ClaimDelegation variant index moved");

    #[derive(serde::Deserialize)]
    enum LegacyV7TrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
        #[allow(dead_code)]
        Access { mode: AccessMode, clock: u64, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
    }

    #[derive(serde::Deserialize)]
    enum LegacyV7MeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(LegacyV7TrustEntry),
        #[allow(dead_code)]
        SignedSync(crate::security::identity::SignedWrite),
        #[allow(dead_code)]
        Request(crate::security::onboard::JoinRequest),
        #[allow(dead_code)]
        Epoch(crate::security::epoch::EpochAnnounce),
        #[allow(dead_code)]
        Sealed(crate::security::epoch::SealedMsg),
        #[allow(dead_code)]
        AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
        #[allow(dead_code)]
        AuthCompleteRequest,
    }

    assert!(postcard::from_bytes::<LegacyV7TrustEntry>(&bound_genesis_bytes).is_err());
    assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_bound_genesis_bytes).is_err());
    assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_delegation_bytes).is_err());

    // v7 peers still decode all v7 frames cleanly from a v8 peer on a legacy board.
    for msg in [
        MeshMsg::Trust(creator.genesis()),
        MeshMsg::Trust(creator.set_access(AccessMode::LinkViewer, 1, [0; 16])),
        MeshMsg::AuthComplete { id: [1; 32], founder: Some(creator.id()) },
        MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }),
    ] {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&bytes).is_ok());
    }
}

/// Pin all 13 `MeshMsg` variant indexes (0..=12, including v8 `ClaimDelegation` = 11 and v9 `InboxOverflow` = 12).
#[test]
fn mesh_msg_variant_indexes_are_pinned() {
    use crate::security::identity::{DeviceKey, SignedWrite};
    let k = DeviceKey::from_seed(&[5u8; 32]);
    let cases: Vec<(MeshMsg, u8)> = vec![
        (MeshMsg::Sync(SyncMsg::Resync { path: "p".into() }), 0),
        (MeshMsg::Presence { id: [0; 32], neighbors: vec![] }, 1),
        (MeshMsg::Chunk { id: 1, index: 0, total: 2, bytes: vec![9] }, 2),
        (MeshMsg::Version { id: [0; 32], proto: 1 }, 3),
        (MeshMsg::Trust(k.genesis()), 4),
        (MeshMsg::SignedSync(SignedWrite { author: [0; 32], sig: vec![], payload: vec![] }), 5),
        (MeshMsg::Request(crate::security::onboard::JoinRequest::create(&k, "x")), 6),
        (MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![])), 7),
        (MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![] }), 8),
        (MeshMsg::AuthComplete { id: [0; 32], founder: None }, 9),
        (MeshMsg::AuthCompleteRequest, 10),
        (MeshMsg::ClaimDelegation(k.delegate_claim(&[1; 32], [2; 32], [3; 16])), 11),
        (sign_inbox_overflow(&k, &[1; 32]), 12),
    ];
    for (msg, index) in cases {
        let bytes = postcard::to_allocvec(&msg).unwrap();
        assert_eq!(bytes[0], index, "MeshMsg variant index moved");
    }
}

/// Pin all 8 `TrustEntry` variant indexes (0..=7, including v8 `BoundGenesis` = 6 and v9 `Server` = 7).
#[test]
fn trust_entry_variant_indexes_are_pinned() {
    use crate::security::epoch::AccessMode;
    use crate::security::identity::{DeviceKey, Role, ServerSpec, TrustEntry};
    use crate::security::passkey::{PasskeyAssertion, PasskeyCredential, ALG_ES256};
    let k = DeviceKey::from_seed(&[7u8; 32]);
    let cred = PasskeyCredential { id: vec![1; 16], alg: ALG_ES256, public_key: vec![4; 65], rp_id: "localhost".into() };
    let link = TrustEntry::PasskeyLink {
        device: [2; 32],
        cred_id: vec![1; 16],
        nonce: [3; 16],
        assertion: PasskeyAssertion {
            authenticator_data: vec![0; 37],
            client_data_json: b"{}".to_vec(),
            signature: vec![1],
        },
    };
    let spec = ServerSpec {
        wake_url: "https://wake.example.com/wake".into(),
        head_base_url: Some("https://heads.example.com".into()),
        endpoint_id: [9; 32],
        device_id: [8; 32],
    };
    let cases: Vec<(TrustEntry, u8)> = vec![
        (k.genesis(), 0),
        (k.grant([1; 32], Role::Member, [0; 16]), 1),
        (k.revoke([1; 32], [0; 16]), 2),
        (k.register_passkey(cred, Role::Admin, [0; 16]), 3),
        (link, 4),
        (k.set_access(AccessMode::LinkViewer, 1, [0; 16]), 5),
        (k.bound_genesis(&[1; 32], None), 6),
        (k.set_server(&[1; 32], Some(spec), 1, [0; 16]), 7),
    ];
    for (e, index) in cases {
        assert_eq!(postcard::to_allocvec(&e).unwrap()[0], index, "TrustEntry variant index moved");
        let mesh_bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
        assert_eq!(&mesh_bytes[..2], [4, index], "MeshMsg::Trust(..) wire prefix moved");
    }
}
/// Protocol v9: APPENDED `TrustEntry::Server` (index 7) and `MeshMsg::InboxOverflow` (index 12).
/// Prove a v8 decoder skips both cleanly while decoding v8 frames, and test `sign_inbox_overflow` / `verify_inbox_overflow`.
#[test]
fn v8_decoder_rejects_v9_variants_cleanly() {
    use crate::security::epoch::AccessMode;
    use crate::security::identity::{BoardBinding, ClaimDelegation, DeviceKey, Role, ServerSpec, TrustLog};
    use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

    #[derive(serde::Deserialize)]
    enum LegacyV8TrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
        #[allow(dead_code)]
        Access { mode: AccessMode, clock: u64, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        BoundGenesis { founder: [u8; 32], delegation: Option<ClaimDelegation>, sig: Vec<u8> },
    }

    #[derive(serde::Deserialize)]
    enum LegacyV8MeshMsg {
        #[allow(dead_code)]
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        #[allow(dead_code)]
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(LegacyV8TrustEntry),
        #[allow(dead_code)]
        SignedSync(crate::security::identity::SignedWrite),
        #[allow(dead_code)]
        Request(crate::security::onboard::JoinRequest),
        #[allow(dead_code)]
        Epoch(crate::security::epoch::EpochAnnounce),
        #[allow(dead_code)]
        Sealed(crate::security::epoch::SealedMsg),
        #[allow(dead_code)]
        AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
        #[allow(dead_code)]
        AuthCompleteRequest,
        #[allow(dead_code)]
        ClaimDelegation(ClaimDelegation),
    }

    let founder = DeviceKey::from_seed(&[11u8; 32]);
    let srv = DeviceKey::from_seed(&[12u8; 32]);
    let topic = [0x55; 32];
    let spec = ServerSpec {
        wake_url: "https://wake.example.com/wake".into(),
        head_base_url: None,
        endpoint_id: [1; 32],
        device_id: srv.id(),
    };
    let server_entry = founder.set_server(&topic, Some(spec), 1, [2; 16]);
    let server_bytes = postcard::to_allocvec(&server_entry).unwrap();
    let mesh_server_bytes = postcard::to_allocvec(&MeshMsg::Trust(server_entry)).unwrap();
    let overflow_msg = sign_inbox_overflow(&srv, &topic);
    let overflow_bytes = postcard::to_allocvec(&overflow_msg).unwrap();

    assert!(postcard::from_bytes::<LegacyV8TrustEntry>(&server_bytes).is_err());
    assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&mesh_server_bytes).is_err());
    assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&overflow_bytes).is_err());

    // Sanity: v8 still decodes v8 frames.
    let bound_bytes = postcard::to_allocvec(&MeshMsg::Trust(founder.bound_genesis(&topic, None))).unwrap();
    assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&bound_bytes).is_ok());

    // Verify sign_inbox_overflow / verify_inbox_overflow authorization + board scoping.
    let mut trust = TrustLog::new();
    trust.set_board(BoardBinding::legacy(topic));
    trust.apply(founder.genesis());
    if let MeshMsg::InboxOverflow { by, sig } = overflow_msg {
        assert!(!verify_inbox_overflow(&topic, &by, &sig, &trust), "unauthorized device rejected");
        trust.apply(founder.grant(srv.id(), Role::Member, [3; 16]));
        assert!(verify_inbox_overflow(&topic, &by, &sig, &trust), "authorized member verifies");
        assert!(!verify_inbox_overflow(&[0x99; 32], &by, &sig, &trust), "wrong board rejected");
        trust.apply(founder.revoke(srv.id(), [4; 16]));
        assert!(!verify_inbox_overflow(&topic, &by, &sig, &trust), "revoked member rejected");
    } else {
        panic!("expected InboxOverflow");
    }
}

/// A peer answers each neighbor's `AuthCompleteRequest` at most once per
/// `AUTH_COMPLETE_ANSWER_MS`, so a waiting browser that asks every
/// `AUTH_COMPLETE_REQUEST_MS` always gets an answer.
#[test]
fn auth_complete_answers_once_per_window_per_neighbor() {
    let mut answers = AuthCompleteAnswers::default();
    let (a, b) = ([1; 32], [2; 32]);
    assert!(answers.due(a, 1_000));
    assert!(!answers.due(a, 1_000 + AUTH_COMPLETE_ANSWER_MS - 1), "asked again too soon");
    assert!(answers.due(b, 1_500), "another neighbor has its own window");
    assert!(answers.due(a, 1_000 + AUTH_COMPLETE_ANSWER_MS));
    assert!(answers.due(b, 1_500 + AUTH_COMPLETE_REQUEST_MS), "an honest asker's next request");
}

/// The mismatch detector: an announced different version flags once;
/// presence-without-announcement flags v0 on the second strike OR after
/// the grace period; matching versions never flag; an announcement clears
/// suspicion.
#[test]
fn version_monitor_flags_mismatches_and_v0_peers() {
    let mut m = VersionMonitor::new();
    let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);

    // Matching version: never flagged.
    assert!(m.on_version(a, PROTOCOL_VERSION).is_none());
    assert!(m.on_presence(a, 0).is_none() && m.on_presence(a, 0).is_none());

    // Different version: flagged exactly once.
    assert_eq!(m.on_version(b, 99), Some(PeerVersion { id: b, proto: 99 }));
    assert!(m.on_version(b, 99).is_none(), "flag once");

    // Presence-only peer: first strike tolerated (reordering), second flags v0.
    assert!(m.on_presence(c, 0).is_none());
    assert_eq!(m.on_presence(c, 1), Some(PeerVersion { id: c, proto: 0 }));
    assert!(m.on_presence(c, 2).is_none(), "flag once");

    assert_eq!(
        m.mismatched(),
        vec![PeerVersion { id: b, proto: 99 }, PeerVersion { id: c, proto: 0 }],
    );
    assert_eq!(m.peers().len(), 3);

    // A late announcement upgrades a suspect before the second strike.
    let mut m2 = VersionMonitor::new();
    assert!(m2.on_presence(a, 0).is_none());
    assert!(m2.on_version(a, PROTOCOL_VERSION).is_none());
    assert!(m2.on_presence(a, 1).is_none(), "announced peer never strikes");
    assert!(m2.mismatched().is_empty());
}

/// A quiet two-peer mesh sees only ONE presence from an old host — the
/// grace tick must still flag it, and must not flag inside the grace.
#[test]
fn version_monitor_grace_tick_flags_quiet_v0_peer() {
    let mut m = VersionMonitor::new();
    let old = [7u8; 32];
    assert!(m.on_presence(old, 1_000).is_none(), "single presence: not yet");
    assert!(m.tick(1_000 + VERSION_GRACE_MS - 1).is_empty(), "inside grace");
    assert_eq!(
        m.tick(1_000 + VERSION_GRACE_MS),
        vec![PeerVersion { id: old, proto: 0 }],
        "grace expiry flags the quiet pre-versioning peer",
    );
    assert!(m.tick(1_000 + 2 * VERSION_GRACE_MS).is_empty(), "flag once");

    // An announcement inside the grace prevents the flag entirely.
    let mut m2 = VersionMonitor::new();
    let new = [8u8; 32];
    assert!(m2.on_presence(new, 1_000).is_none());
    assert!(m2.on_version(new, PROTOCOL_VERSION).is_none());
    assert!(m2.tick(1_000 + 2 * VERSION_GRACE_MS).is_empty(), "announced in time");
}

/// The text/LWW `Syncer` ignores the strategy channel: no persist, no reply.
#[test]
fn syncer_ignores_strategy_channel_messages() {
    let mut s = Syncer::new("a");
    s.local_text("note.md", "hi\n");
    let (persist, replies) =
        s.apply(SyncMsg::StratAdvert { path: "x.bin".into(), sv: vec![], reply: true });
    assert!(persist.is_none() && replies.is_empty());
    let (persist, replies) =
        s.apply(SyncMsg::StratDelta { path: "x.bin".into(), bytes: vec![1] });
    assert!(persist.is_none() && replies.is_empty());
    let (persist, replies) =
        s.apply(SyncMsg::StratDelete { path: "x.bin".into(), ids: vec![1], seen: vec![] });
    assert!(persist.is_none() && replies.is_empty());
}

/// Pin `Role` variant indices (`Admin=0, Member=1, Viewer=2, Drop=3`) and
/// `TrustEntry::Grant` (1) / `TrustEntry::GrantDrop` (8) wire compatibility.
#[test]
fn role_and_trust_entry_wire_compat() {
    use crate::security::identity::{DeviceKey, Role, TrustEntry};

    assert_eq!(postcard::to_allocvec(&Role::Admin).unwrap(), vec![0]);
    assert_eq!(postcard::to_allocvec(&Role::Member).unwrap(), vec![1]);
    assert_eq!(postcard::to_allocvec(&Role::Viewer).unwrap(), vec![2]);
    assert_eq!(postcard::to_allocvec(&Role::Drop).unwrap(), vec![3]);

    let f = DeviceKey::from_seed(&[1; 32]);
    let peer = [2u8; 32];
    let grant_member = f.grant(peer, Role::Member, [3; 16]);
    let grant_viewer = f.grant(peer, Role::Viewer, [4; 16]);
    let grant_drop = f.grant_drop(peer, "drop-02020202/".into(), [5; 16]);

    let gm_bytes = postcard::to_allocvec(&grant_member).unwrap();
    let gv_bytes = postcard::to_allocvec(&grant_viewer).unwrap();
    let gd_bytes = postcard::to_allocvec(&grant_drop).unwrap();
    assert_eq!(gm_bytes[0], 1, "TrustEntry::Grant index must stay 1");
    assert_eq!(gv_bytes[0], 1, "TrustEntry::Grant index must stay 1");
    assert_eq!(gd_bytes[0], 8, "TrustEntry::GrantDrop index must be 8");

    /// Legacy v10 `Role` (only Admin=0, Member=1) and `TrustEntry` (variants 0..=7).
    #[derive(serde::Deserialize)]
    enum LegacyRole {
        #[allow(dead_code)]
        Admin,
        #[allow(dead_code)]
        Member,
    }
    #[derive(serde::Deserialize)]
    enum LegacyTrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: LegacyRole, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
    }

    assert!(
        postcard::from_bytes::<LegacyTrustEntry>(&gm_bytes).is_ok(),
        "legacy v10 peers must still decode Member grants identically"
    );
    assert!(
        postcard::from_bytes::<LegacyTrustEntry>(&gv_bytes).is_err(),
        "legacy v10 peers must reject (fail closed) Viewer grants"
    );
    assert!(
        postcard::from_bytes::<LegacyTrustEntry>(&gd_bytes).is_err(),
        "legacy v10 peers must reject (fail closed) GrantDrop entries"
    );

    // Round-trip GrantDrop through current TrustEntry.
    match postcard::from_bytes::<TrustEntry>(&gd_bytes).unwrap() {
        TrustEntry::GrantDrop { device, prefix, by, nonce, .. } => {
            assert_eq!(device, peer);
            assert_eq!(prefix, "drop-02020202/");
            assert_eq!(by, f.id());
            assert_eq!(nonce, [5; 16]);
        }
        other => panic!("expected GrantDrop, got {other:?}"),
    }
}
