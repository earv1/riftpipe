use super::*;
use riftpipe_core::security::identity::{DeviceKey, Role};

/// A `Role::Viewer` on a restricted board receives sealed state from the host via
/// `Hello` -> `apply_read_only`, cannot broadcast local edits (`view_only()`), and
/// any rogue signed+sealed writes it crafts are dropped by the host without touching disk.
#[test]
fn viewer_receives_sealed_state_and_host_rejects_rogue_writes() {
    let df = dir("dir-roles-viewer-f");
    let dv = dir("dir-roles-viewer-v");

    let mut founder = founder_peer();
    let viewer_key = DeviceKey::from_seed(&[20u8; 32]);
    let viewer_id = viewer_key.id();

    let grant_msgs = founder.grant_with_role(viewer_id, Role::Viewer, &df);
    assert!(!grant_msgs.is_empty(), "grant_with_role emits trust/epoch messages");

    let mut viewer = restricted_peer(20);
    join(&mut founder, &df, &mut viewer, &dv);

    assert_eq!(viewer.my_role(), Some(Role::Viewer));
    assert_eq!(viewer.my_drop_prefix(), None);
    assert!(!viewer.is_drop());
    assert!(viewer.view_only(), "Role::Viewer must be view_only");
    assert_eq!(viewer.write_block(), Some("view-only"));
    assert_eq!(viewer.epoch_held(), Some(1), "Viewer must be wrapped into epoch 1");

    // Host has existing files on disk.
    std::fs::write(df.join("readme.bin"), b"board data").unwrap();
    let _ = founder.local_changes(&df.join("readme.bin"), &df);
    let _ = save_text(&mut founder, &df, "hello viewer\n");

    // Honest Viewer sends Hello -> host answers via apply_read_only with sealed state.
    let hello = viewer.sign_mesh(viewer.hello()).expect("Viewer can sign Hello");
    assert!(matches!(hello, MeshMsg::Sealed(_)), "Viewer Hello on restricted board is sealed");
    let ob = founder.authorize_and_apply(hello, &df);
    assert!(!ob.swarm.is_empty(), "host replies to Viewer Hello with sealed board state");
    for reply in ob.swarm {
        assert!(matches!(reply, MeshMsg::Sealed(_)), "host replies must be sealed under epoch");
        viewer.authorize_and_apply(wire(&reply), &dv);
    }
    assert_eq!(std::fs::read(dv.join("readme.bin")).unwrap(), b"board data");
    assert_eq!(std::fs::read_to_string(dv.join("card.md")).unwrap(), "hello viewer\n");

    // Viewer's local edits are suppressed by sign_local.
    std::fs::write(dv.join("local.bin"), b"nope").unwrap();
    for msg in viewer.local_changes(&dv.join("local.bin"), &dv) {
        assert!(viewer.sign_local(msg).is_none(), "Viewer must not broadcast local edits");
    }

    // Rogue Viewer crafts signed+sealed Lww and Delete directly under epoch 1.
    let seal_as_viewer = |msg: &SyncMsg| -> MeshMsg {
        let plain = postcard::to_allocvec(msg).unwrap();
        let inner = MeshMsg::SignedSync(viewer_key.sign_write(plain));
        viewer
            .epochs()
            .unwrap()
            .seal(&inner, viewer.trust_log())
            .expect("Viewer holds epoch 1 and can seal")
    };

    founder.authorize_and_apply(seal_as_viewer(&lww("rogue.bin", b"pwned")), &df);
    assert!(!df.join("rogue.bin").exists(), "host must drop rogue Viewer Lww create");

    founder.authorize_and_apply(
        seal_as_viewer(&SyncMsg::Lww {
            path: "readme.bin".into(),
            version: u64::MAX,
            bytes: b"corrupted".to_vec(),
        }),
        &df,
    );
    assert_eq!(std::fs::read(df.join("readme.bin")).unwrap(), b"board data", "host must drop rogue Viewer overwrite");

    founder.authorize_and_apply(
        seal_as_viewer(&SyncMsg::Delete {
            path: "readme.bin".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        }),
        &df,
    );
    assert!(df.join("readme.bin").exists(), "host must drop rogue Viewer Delete");

    for d in [&df, &dv] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A `Role::Drop` peer on a restricted board can create new files under its granted
/// prefix, while overwrites, deletes, out-of-prefix writes, and read requests (`Hello`)
/// are rejected without modifying existing files or leaking board state.
#[test]
fn drop_peer_create_under_prefix_and_reject_overwrite_delete_out_of_prefix() {
    let df = dir("dir-roles-drop-f");
    let dd = dir("dir-roles-drop-d");

    let mut founder = founder_peer();
    let drop_key = DeviceKey::from_seed(&[21u8; 32]);
    let drop_id = drop_key.id();
    let prefix = "drop-aabbccdd/".to_string();

    let grant_msgs = founder.grant_drop(drop_id, prefix.clone(), &df);
    assert!(!grant_msgs.is_empty(), "grant_drop emits trust/epoch messages");

    let mut dropper = restricted_peer(21);
    join(&mut founder, &df, &mut dropper, &dd);

    assert_eq!(dropper.my_role(), Some(Role::Drop));
    assert_eq!(dropper.my_drop_prefix(), Some("drop-aabbccdd/"));
    assert!(dropper.is_drop());
    assert!(!dropper.view_only());
    assert_eq!(dropper.epoch_held(), Some(1), "Drop peer must be wrapped into epoch 1");

    // Host has an existing private file outside the drop prefix.
    std::fs::write(df.join("secret.bin"), b"top secret").unwrap();
    let _ = founder.local_changes(&df.join("secret.bin"), &df);

    // 1. Drop peer creates a new binary file under its prefix -> persisted, no replies.
    let create_bin = dropper
        .sign_mesh(lww("drop-aabbccdd/receipt.bin", b"first deposit"))
        .expect("Drop peer seals in-prefix create");
    let ob = founder.authorize_and_apply(create_bin, &df);
    assert!(ob.swarm.is_empty(), "host must never send replies to a Drop peer");
    assert_eq!(
        std::fs::read(df.join("drop-aabbccdd/receipt.bin")).unwrap(),
        b"first deposit"
    );

    // 2. Drop peer creates a new text file under its prefix -> persisted, no replies.
    std::fs::create_dir_all(dd.join("drop-aabbccdd")).unwrap();
    std::fs::write(dd.join("drop-aabbccdd/note.md"), "dropped note\n").unwrap();
    for msg in dropper.local_changes(&dd.join("drop-aabbccdd/note.md"), &dd) {
        let sealed = dropper.sign_mesh(msg).expect("Drop peer seals text create");
        let ob = founder.authorize_and_apply(sealed, &df);
        assert!(ob.swarm.is_empty(), "host must never reply to Drop text create");
    }
    assert_eq!(
        std::fs::read_to_string(df.join("drop-aabbccdd/note.md")).unwrap(),
        "dropped note\n"
    );

    // 3. Overwrite attempt on existing dropped file -> rejected, content unchanged.
    let overwrite = dropper
        .sign_mesh(SyncMsg::Lww {
            path: "drop-aabbccdd/receipt.bin".into(),
            version: u64::MAX,
            bytes: b"overwritten".to_vec(),
        })
        .unwrap();
    let ob = founder.authorize_and_apply(overwrite, &df);
    assert!(ob.swarm.is_empty());
    assert_eq!(
        std::fs::read(df.join("drop-aabbccdd/receipt.bin")).unwrap(),
        b"first deposit",
        "Drop overwrite must be rejected"
    );

    // Helper to forge signed+sealed messages directly as a rogue Drop peer
    // (bypassing the honest Drop peer's own outbound sign_mesh guard).
    let seal_as_drop = |msg: &SyncMsg| -> MeshMsg {
        let plain = postcard::to_allocvec(msg).unwrap();
        let inner = MeshMsg::SignedSync(drop_key.sign_write(plain));
        dropper
            .epochs()
            .unwrap()
            .seal(&inner, dropper.trust_log())
            .expect("Drop holds epoch 1 and can seal")
    };

    // 4. Delete attempt on existing dropped file -> honest sign_mesh refuses, and forged Delete is rejected.
    let make_del = || SyncMsg::Delete {
        path: "drop-aabbccdd/receipt.bin".into(),
        ids: vec![1],
        seen: vec![],
        origin: None,
        vv: vec![],
        version: u64::MAX,
    };
    assert!(dropper.sign_mesh(make_del()).is_none(), "honest Drop peer refuses to sign Delete");
    let ob = founder.authorize_and_apply(seal_as_drop(&make_del()), &df);
    assert!(ob.swarm.is_empty());
    assert!(
        df.join("drop-aabbccdd/receipt.bin").exists(),
        "Drop delete must be rejected"
    );

    // 5. Out-of-prefix create -> rejected, file not created.
    let ob = founder.authorize_and_apply(seal_as_drop(&lww("other/sneaky.bin", b"nope")), &df);
    assert!(ob.swarm.is_empty());
    assert!(!df.join("other/sneaky.bin").exists(), "out-of-prefix Drop write must be rejected");

    // 6. Drop peer sending Hello -> host must NOT reply with board state.
    let ob = founder.authorize_and_apply(seal_as_drop(&dropper.hello()), &df);
    assert!(ob.swarm.is_empty(), "host must not reply to Drop peer Hello");

    // 7. Large-file BlobManifest drop: dropper rewrites path under prefix, host accepts
    //    create-only pending blob and marks it drop-pending, and rejects overwrite attempts.
    let make_manifest = |data: &[u8]| {
        let h = *blake3::hash(data).as_bytes();
        riftpipe_core::sync::blob::BlobManifest {
            file_hash: h,
            total_len: data.len() as u64,
            chunk_size: riftpipe_core::sync::blob::DEFAULT_CHUNK_SIZE,
            chunk_hashes: vec![h],
        }
    };
    let blob_manifest = make_manifest(b"large-drop-payload-bytes");
    let raw_manifest_msg = SyncMsg::BlobManifest {
        path: "big.bin".into(),
        version: 1,
        manifest: blob_manifest.clone(),
    };
    let signed_manifest = dropper
        .sign_mesh(raw_manifest_msg)
        .expect("Drop peer must be allowed to sign BlobManifest");
    let ob = founder.authorize_and_apply(signed_manifest, &df);
    assert!(ob.swarm.is_empty(), "host must not reply to Drop peer BlobManifest");
    let expected_drop_path = "drop-aabbccdd/big.bin";
    assert!(
        founder.is_blob_pending(expected_drop_path, 1, &blob_manifest.file_hash),
        "host must accept prefixed Drop BlobManifest into pending_blobs"
    );
    assert!(
        founder.is_drop_pending_blob(expected_drop_path),
        "host must track dropped blob as create-only drop_pending_blob"
    );

    // Overwrite attempt with a second BlobManifest for the same path must be rejected.
    let overwrite_manifest = make_manifest(b"overwritten-large-payload");
    let signed_overwrite = dropper
        .sign_mesh(SyncMsg::BlobManifest {
            path: "big.bin".into(),
            version: 2,
            manifest: overwrite_manifest.clone(),
        })
        .expect("Drop peer signs BlobManifest");
    let ob = founder.authorize_and_apply(signed_overwrite, &df);
    assert!(ob.swarm.is_empty());
    assert!(
        founder.is_blob_pending(expected_drop_path, 1, &blob_manifest.file_hash),
        "original pending drop blob must remain untouched"
    );
    assert!(
        !founder.is_blob_pending(expected_drop_path, 2, &overwrite_manifest.file_hash),
        "overwrite BlobManifest from Drop peer must be rejected"
    );

    for d in [&df, &dd] {
        std::fs::remove_dir_all(d).ok();
    }
}
