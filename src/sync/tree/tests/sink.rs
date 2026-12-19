use super::*;

/// An allow-listed sink must defer root-origin `.md` conflicts on non-allow-listed paths
/// (so local stale/conflicting edits never block inbound convergence or emit outbound mutations),
/// while still publishing edits under its allow-list.
#[test]
fn allow_listed_sink_defers_disallowed_md_conflicts_and_publishes_allowed_paths() {
    let sink_dir = dir("allow-listed-sink-md-conflict");
    std::fs::write(sink_dir.join("board.md"), "stale local board\n").unwrap();
    std::fs::create_dir_all(sink_dir.join("checkpoints")).unwrap();
    std::fs::write(sink_dir.join("checkpoints/note.md"), "sink checkpoint\n").unwrap();

    let mut sink = TreePeer::new();
    sink.set_sync_mode(SyncMode::sink_allowing(["checkpoints/"]));
    sink.seed(&sink_dir);

    // Local edits to non-allow-listed paths never emit outbound mutations.
    std::fs::write(sink_dir.join("board.md"), "local edit on disallowed path\n").unwrap();
    assert!(
        sink.watch_event(&sink_dir.join("board.md"), &sink_dir).is_empty(),
        "non-allow-listed watch event must emit zero outbound messages"
    );
    assert!(
        sink.local_changes(&sink_dir.join("board.md"), &sink_dir).is_empty(),
        "non-allow-listed local_changes must emit zero outbound messages"
    );

    // Peer ID "!" is lexicographically smaller than any hex TreePeer id, so without
    // per-path conflict deferral the sink would reject the remote doc and keep its local copy.
    let mut writer = riftpipe_core::sync::Syncer::new("!");
    writer.local_text("board.md", "writer truth\n");
    let writer_delta = writer
        .full_state()
        .into_iter()
        .find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md"))
        .expect("writer TextDelta for board.md");

    let replies = sink.apply_and_persist(writer_delta, &sink_dir);
    assert!(
        replies.is_empty(),
        "applying disallowed .md conflict must not emit outbound mutations (got {})",
        replies.len()
    );
    assert_eq!(
        std::fs::read_to_string(sink_dir.join("board.md")).unwrap(),
        "writer truth\n",
        "allow-listed sink must adopt writer's non-allow-listed .md over local conflict"
    );

    // Allow-listed paths still emit outbound mutations.
    std::fs::write(sink_dir.join("checkpoints/note.md"), "sink checkpoint v2\n").unwrap();
    let allowed = sink.watch_event(&sink_dir.join("checkpoints/note.md"), &sink_dir);
    assert!(
        allowed
            .iter()
            .any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "checkpoints/note.md")),
        "allow-listed .md edits must still publish outbound (got {})",
        allowed.len()
    );
    assert!(
        sink.full_state().iter().all(|m| match m {
            SyncMsg::TextDelta { path, .. }
            | SyncMsg::Lww { path, .. }
            | SyncMsg::Delete { path, .. }
            | SyncMsg::Restore { path, .. }
            | SyncMsg::WalFrames { path, .. }
            | SyncMsg::Record { path, .. }
            | SyncMsg::StratAdvert { path, .. }
            | SyncMsg::StratDelta { path, .. }
            | SyncMsg::StratDelete { path, .. } => path.starts_with("checkpoints/"),
            _ => true,
        }),
        "full_state must only include allow-listed paths"
    );
}

/// A strict sink emits zero outbound mutations from watch events, local scans, deletes, or full_state,
/// and adopts remote `.md` content over local conflicting files.
#[test]
fn strict_sink_emits_zero_outbound_and_converges_md() {
    let sink_dir = dir("strict-sink-md-conflict");
    std::fs::write(sink_dir.join("board.md"), "local strict sink copy\n").unwrap();
    std::fs::write(sink_dir.join("data.json"), "{\"local\":true}").unwrap();

    let mut sink = TreePeer::new();
    sink.set_sync_mode(SyncMode::sink());
    sink.seed(&sink_dir);

    assert!(sink.full_state().is_empty(), "strict sink full_state must be empty");

    std::fs::write(sink_dir.join("data.json"), "{\"local\":2}").unwrap();
    assert!(sink.watch_event(&sink_dir.join("data.json"), &sink_dir).is_empty());
    std::fs::remove_file(sink_dir.join("data.json")).unwrap();
    assert!(sink.detect_missing(&sink_dir).is_empty());
    assert!(sink.detect_missing(&sink_dir).is_empty());

    let mut writer = riftpipe_core::sync::Syncer::new("!");
    writer.local_text("board.md", "authoritative writer\n");
    let delta = writer
        .full_state()
        .into_iter()
        .find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md"))
        .unwrap();
    let replies = sink.apply_and_persist(delta, &sink_dir);
    assert!(replies.is_empty());
    assert_eq!(std::fs::read_to_string(sink_dir.join("board.md")).unwrap(), "authoritative writer\n");
}

/// A sink holding local-only `.md`, `.wal`, or LWW files outside its allow-list must NOT
/// advertise them in `Hello` (avoiding both metadata leaks and infinite peer anti-entropy
/// loops), while still advertising allow-listed files and previously-synced remote state
/// across restarts without creating offline local edits or tombstones.
#[test]
fn sink_seed_omits_local_only_files_from_hello_and_preserves_synced_state_on_restart() {
    let sink_dir = dir("sink-hello-no-local-leak");
    std::fs::write(sink_dir.join("private.md"), "local-only secret note\n").unwrap();
    std::fs::write(sink_dir.join("local.wal"), "{\"local\":1}\n").unwrap();
    std::fs::write(sink_dir.join("private.json"), "{\"secret\":true}").unwrap();
    std::fs::create_dir_all(sink_dir.join("checkpoints")).unwrap();
    std::fs::write(sink_dir.join("checkpoints/cursor.json"), "{\"seq\":0}").unwrap();
    std::fs::write(sink_dir.join("checkpoints/log.wal"), "{\"cp\":1}\n").unwrap();

    let mut sink = TreePeer::new();
    sink.set_sync_mode(SyncMode::sink_allowing(["checkpoints/"]));
    sink.seed(&sink_dir);

    let hello_paths = |hello: &SyncMsg| -> (Vec<String>, Vec<String>) {
        match hello {
            SyncMsg::Hello { versions, lww_versions } => (
                versions.iter().map(|(p, _)| p.clone()).collect(),
                lww_versions.iter().map(|(p, _)| p.clone()).collect(),
            ),
            _ => panic!("expected Hello"),
        }
    };

    let (versions, lww_versions) = hello_paths(&sink.hello());
    assert!(
        !versions.iter().any(|p| p == "private.md" || p == "local.wal"),
        "sink Hello must omit local-only .md and .wal paths (got versions={versions:?})"
    );
    assert!(
        !lww_versions.iter().any(|p| p == "private.json"),
        "sink Hello must omit local-only LWW paths (got lww={lww_versions:?})"
    );
    assert!(
        versions.iter().any(|p| p == "checkpoints/log.wal"),
        "allow-listed .wal must be seeded into Hello (got versions={versions:?})"
    );
    assert!(
        lww_versions.iter().any(|p| p == "checkpoints/cursor.json"),
        "allow-listed LWW must be seeded into Hello (got lww={lww_versions:?})"
    );

    // A strict sink holding the same local-only files emits an empty Hello, so an empty peer
    // never sees `they_ahead == true` and never loops on Resync.
    let strict_dir = dir("strict-sink-hello-empty");
    std::fs::write(strict_dir.join("private.md"), "local-only\n").unwrap();
    std::fs::write(strict_dir.join("local.wal"), "{\"local\":1}\n").unwrap();
    std::fs::write(strict_dir.join("private.json"), "{\"local\":true}").unwrap();
    let mut strict = TreePeer::new();
    strict.set_sync_mode(SyncMode::sink());
    strict.seed(&strict_dir);

    let strict_hello = strict.hello();
    let (sv, sl) = hello_paths(&strict_hello);
    assert!(sv.is_empty(), "strict sink with only local files must have empty versions: {sv:?}");
    assert!(sl.is_empty(), "strict sink with only local files must have empty lww_versions: {sl:?}");
    let remote = riftpipe_core::sync::Syncer::new("remote-writer");
    let cmp = remote.compare_hello(&strict_hello).expect("compare Hello");
    assert!(!cmp.they_ahead, "peer must not see strict sink as ahead for local-only files");
    assert!(cmp.consistent());

    // Now receive real writer state across .md, .wal, and LWW, then restart the strict sink
    // with offline local edits/deletes on those synced files: the restarted sink must still
    // advertise previously-synced state (no full re-send) and NEVER claim to be ahead of writer.
    let mut writer = riftpipe_core::sync::Syncer::new("remote-writer");
    writer.local_text("synced.md", "writer md\n");
    let _ = writer.wal_observe("synced.wal", "{\"w\":1}\n");
    let _ = writer.local_lww("synced.json", b"{\"w\":1}".to_vec(), 100);
    let _ = writer.local_lww("clean.json", b"{\"c\":1}".to_vec(), 100);
    for msg in writer.full_state() {
        let replies = strict.apply_and_persist(msg, &strict_dir);
        assert!(replies.is_empty(), "strict sink must emit no replies on apply");
    }

    // Mutate synced.md and synced.json, append a raw local line to synced.wal, leave clean.json
    // intact, then simulate restart with a fresh strict TreePeer.
    std::fs::write(strict_dir.join("synced.md"), "offline local edit\n").unwrap();
    let mut wal_text = std::fs::read_to_string(strict_dir.join("synced.wal")).unwrap();
    wal_text.push_str("{\"offline_local\":999}\n");
    std::fs::write(strict_dir.join("synced.wal"), wal_text).unwrap();
    std::fs::remove_file(strict_dir.join("synced.json")).unwrap();

    drop(strict);
    let mut restarted = TreePeer::new();
    restarted.set_sync_mode(SyncMode::sink());
    restarted.seed(&strict_dir);

    let restarted_hello = restarted.hello();
    let (rv, rl) = hello_paths(&restarted_hello);
    assert!(rv.iter().any(|p| p == "synced.md"), "restarted sink must retain synced.md: {rv:?}");
    assert!(rv.iter().any(|p| p == "synced.wal"), "restarted sink must retain synced.wal: {rv:?}");
    assert!(rl.iter().any(|p| p == "clean.json"), "restarted sink must retain clean.json: {rl:?}");
    assert!(
        !rv.iter().any(|p| p == "private.md" || p == "local.wal"),
        "restarted sink must still omit local-only files: {rv:?}"
    );
    assert!(
        !rl.iter().any(|p| p == "private.json"),
        "restarted sink must still omit local-only LWW files: {rl:?}"
    );

    let cmp_after = writer.compare_hello(&restarted_hello).expect("compare Hello after restart");
    assert!(
        !cmp_after.they_ahead,
        "restarted sink with offline local edits/deletes must NEVER appear ahead of writer"
    );
}
