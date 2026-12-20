use crate::sync::{
    SyncConfirmTracker, SyncMode, SyncMsg, Syncer, WirePathFilter, WIRE_FILTER_MAX_PATH_LEN,
    WIRE_FILTER_MAX_RULES,
};

#[test]
fn scoped_hello_preserves_existing_postcard_discriminants_and_round_trips() {
    let hello_bytes = postcard::to_allocvec(&SyncMsg::Hello {
        versions: vec![],
        lww_versions: vec![],
    })
    .unwrap();
    assert_eq!(hello_bytes[0], 0);

    let scoped = SyncMsg::ScopedHello {
        inbound: WirePathFilter::Allow {
            exact: vec!["checkpoints/node-a.json".into()],
            prefixes: vec!["in/".into()],
        },
        versions: vec![("in/log.wal".into(), vec![("w1".into(), 3)])],
        lww_versions: vec![("checkpoints/node-a.json".into(), 42)],
    };
    let bytes = postcard::to_allocvec(&scoped).unwrap();
    assert_eq!(bytes[0], 14);
    let decoded: SyncMsg = postcard::from_bytes(&bytes).unwrap();
    match decoded {
        SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
            assert_eq!(
                inbound,
                WirePathFilter::Allow {
                    exact: vec!["checkpoints/node-a.json".into()],
                    prefixes: vec!["in/".into()],
                }
            );
            assert_eq!(versions, vec![("in/log.wal".into(), vec![("w1".into(), 3)])]);
            assert_eq!(lww_versions, vec![("checkpoints/node-a.json".into(), 42)]);
        }
        _ => panic!("expected ScopedHello"),
    }
}

#[test]
fn scoped_hello_omits_out_of_scope_wal_and_preserves_reply_budget() {
    let mut full = Syncer::new("full");
    let mut spoke = Syncer::new("spoke");
    let spoke_mode = SyncMode::scoped(["wanted.wal"], ["spoke/"]);

    // Seed > 256 KiB (WAL_REPLY_MAX_BYTES) in an out-of-scope WAL (`a_huge.wal` sorts BEFORE
    // `wanted.wal`, so without filtering before budget deduction it would starve `wanted.wal`).
    let big_payload = format!("{{\"pad\":\"{}\"}}", "x".repeat(4000));
    let mut lines = Vec::new();
    for _ in 0..80 {
        lines.push(big_payload.as_str());
    }
    let _ = full.local_wal("a_huge.wal", &lines).unwrap();
    let _ = full.local_wal("wanted.wal", &["{\"k\":1}", "{\"k\":2}"]).unwrap();
    let _ = full.local_text("other.md", "secret\n").unwrap();
    let _ = full.local_lww("other.bin", vec![1, 2, 3], 10);

    let hello = spoke.hello_for_mode(&spoke_mode);
    assert!(matches!(hello, SyncMsg::ScopedHello { .. }));

    let applied = full.receive(hello);
    assert!(!applied.replies.is_empty());
    for msg in &applied.replies {
        assert_eq!(
            msg.path(),
            Some("wanted.wal"),
            "full peer must only reply with in-scope wanted.wal, got {:?}",
            msg.path()
        );
    }

    for msg in applied.replies {
        let _ = spoke.receive(msg);
    }
    assert_eq!(
        spoke.wal_canonical_bytes("wanted.wal"),
        full.wal_canonical_bytes("wanted.wal")
    );

    // After catching up, compare_hello reports consistent and a 2nd ScopedHello yields 0 replies.
    let hello2 = spoke.hello_for_mode(&spoke_mode);
    let cmp = full.compare_hello(&hello2).expect("valid ScopedHello");
    assert!(cmp.consistent(), "expected consistent after catch-up, got {cmp:?}");
    assert!(full.receive(hello2).replies.is_empty());
}

#[test]
fn scoped_hello_works_for_read_only_link_viewer() {
    let mut full = Syncer::new("full");
    let _ = full.local_text("allowed/doc.md", "visible\n").unwrap();
    let _ = full.local_text("private/doc.md", "hidden\n").unwrap();

    let viewer = Syncer::new("viewer");
    let mode = SyncMode::scoped(["allowed/"], std::iter::empty::<&str>());
    let hello = viewer.hello_for_mode(&mode);
    assert!(hello.is_read_request());

    let out = full.receive_untrusted_read(hello);
    assert_eq!(out.replies.len(), 1);
    assert_eq!(out.replies[0].path(), Some("allowed/doc.md"));
}

#[test]
fn scoped_hello_rejects_oversized_and_invalid_wire_filters() {
    let mut full = Syncer::new("full");
    let _ = full.local_text("a.md", "hello\n").unwrap();

    let too_many = WirePathFilter::Allow {
        exact: (0..=WIRE_FILTER_MAX_RULES).map(|i| format!("f{i}.md")).collect(),
        prefixes: vec![],
    };
    let msg = SyncMsg::ScopedHello {
        inbound: too_many,
        versions: vec![],
        lww_versions: vec![],
    };
    assert!(full.compare_hello(&msg).is_none());
    assert!(full.receive(msg).replies.is_empty());

    let too_long = WirePathFilter::Allow {
        exact: vec!["a".repeat(WIRE_FILTER_MAX_PATH_LEN + 1)],
        prefixes: vec![],
    };
    assert!(too_long.into_inbound_filter().is_none());

    let traversal = WirePathFilter::Allow {
        exact: vec!["../escape.md".into()],
        prefixes: vec![],
    };
    assert!(traversal.into_inbound_filter().is_none());

    let nul = WirePathFilter::Allow {
        exact: vec!["a\0b.md".into()],
        prefixes: vec![],
    };
    assert!(nul.into_inbound_filter().is_none());

    let mismatched_prefix_in_exact = WirePathFilter::Allow {
        exact: vec!["dir/".into()],
        prefixes: vec![],
    };
    assert!(mismatched_prefix_in_exact.into_inbound_filter().is_none());

    let mismatched_exact_in_prefix = WirePathFilter::Allow {
        exact: vec![],
        prefixes: vec!["file.md".into()],
    };
    assert!(mismatched_exact_in_prefix.into_inbound_filter().is_none());
}

#[test]
fn unscoped_modes_still_emit_plain_hello() {
    let mut s = Syncer::new("peer");
    let _ = s.local_text("a.md", "hi\n").unwrap();
    assert!(matches!(s.hello_for_mode(&SyncMode::ReadWrite), SyncMsg::Hello { .. }));
    assert!(matches!(s.hello_for_mode(&SyncMode::sink()), SyncMsg::Hello { .. }));
    assert!(matches!(
        s.hello_for_mode(&SyncMode::sink_allowing(["checkpoints/"])),
        SyncMsg::Hello { .. }
    ));

    let scoped = SyncMode::upstream_only(["out/"]);
    assert!(matches!(
        s.hello_for_mode(&scoped),
        SyncMsg::ScopedHello { inbound: WirePathFilter::None, .. }
    ));
}

#[test]
fn confirm_tracker_observes_scoped_hello() {
    let mut writer = Syncer::new("writer");
    let mut spoke = Syncer::new("spoke");
    let spoke_mode = SyncMode::scoped(["out.wal"], std::iter::empty::<&str>());

    let msg = writer.local_wal("out.wal", &["{\"ev\":1}"]).unwrap();
    let _ = spoke.receive(msg);

    let mut tracker = SyncConfirmTracker::new();
    let peer_id = [7u8; 32];
    assert!(tracker.observe_hello(peer_id, &spoke.hello_for_mode(&spoke_mode), 1_000));
    let snap = tracker.snapshot(&writer, &SyncMode::ReadWrite);
    assert!(snap.is_local_wal_synced_to_any("out.wal", 0));
}
