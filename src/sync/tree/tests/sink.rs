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
