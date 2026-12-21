use std::path::PathBuf;
use std::time::Duration;

use riftpipe_core::sync::filter::{PathFilter, PathFilterConfig, IGNORE_FILE_NAME};
use riftpipe_core::sync::SyncMsg;

use crate::sync::layout::ContentTarget;

use super::super::fs_watch::scan_files_filtered;
use super::*;

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, bytes).unwrap();
}

#[test]
fn default_ignores_pruned_in_scan_watch_and_sync() {
    let da = dir("filter-default-a");
    let db = dir("filter-default-b");

    write_file(&da, "keep.md", b"# kept\n");
    write_file(&da, ".git/HEAD", b"ref: refs/heads/main\n");
    write_file(&da, "target/debug/app", b"binary");
    write_file(&da, "node_modules/pkg/index.js", b"module.exports = 1;\n");
    write_file(&da, ".DS_Store", b"mac");
    write_file(&da, "swap.swp", b"vim");

    let filter_a = load_path_filter(&da, &PathFilterConfig::default());
    let filter_b = load_path_filter(&db, &PathFilterConfig::default());

    let mut scanned = Vec::new();
    scan_files_filtered(&da, &filter_a, &mut scanned);
    assert_eq!(scanned, vec![da.join("keep.md")]);

    let mut peer_a = TreePeer::new();
    peer_a.set_path_filter(filter_a);
    peer_a.seed(&da);

    let mut peer_b = TreePeer::new();
    peer_b.set_path_filter(filter_b);
    peer_b.seed(&db);

    for msg in peer_a.full_state() {
        peer_b.apply_and_persist(msg, &db);
    }

    // Even direct local_changes calls on ignored files must emit nothing.
    for ignored in [
        ".git/HEAD",
        "target/debug/app",
        "node_modules/pkg/index.js",
        ".DS_Store",
        "swap.swp",
    ] {
        assert!(
            peer_a.local_changes(&da.join(ignored), &da).is_empty(),
            "ignored path {ignored} must not emit outbound messages"
        );
    }

    assert_eq!(std::fs::read_to_string(db.join("keep.md")).unwrap(), "# kept\n");
    assert!(!db.join(".git").exists());
    assert!(!db.join("target").exists());
    assert!(!db.join("node_modules").exists());
    assert!(!db.join(".DS_Store").exists());
    assert!(!db.join("swap.swp").exists());

    std::fs::remove_dir_all(da).unwrap();
    std::fs::remove_dir_all(db).unwrap();
}

#[test]
fn riftpipeignore_with_negation_and_cli_precedence() {
    let da = dir("filter-ignore-a");
    let db = dir("filter-ignore-b");

    write_file(&da, IGNORE_FILE_NAME, b"*.log\n!keep.log\nbuild/\n");
    write_file(&da, "debug.log", b"debug");
    write_file(&da, "keep.log", b"keep");
    write_file(&da, "build/out.bin", b"out");
    write_file(&da, "target/special.txt", b"special");

    // First verify .riftpipeignore negation works without CLI overrides.
    let file_only = load_path_filter(&da, &PathFilterConfig::default());
    assert!(!file_only.allows_file("debug.log"));
    assert!(file_only.allows_file("keep.log"));
    assert!(!file_only.allows_file("build/out.bin"));

    // Now apply CLI --exclude keep.log (overrides !keep.log) and --include target/special.txt
    // (overrides default target/ ignore).
    let cli_cfg = PathFilterConfig {
        exclude_patterns: vec!["keep.log".to_string()],
        include_patterns: vec!["target/special.txt".to_string()],
        ..PathFilterConfig::default()
    };
    let filter_a = load_path_filter(&da, &cli_cfg);
    let filter_b = PathFilter::from_config(&cli_cfg);

    let mut peer_a = TreePeer::new();
    peer_a.set_path_filter(filter_a);
    peer_a.seed(&da);

    let mut peer_b = TreePeer::new();
    peer_b.set_path_filter(filter_b);
    peer_b.seed(&db);

    for msg in peer_a.full_state() {
        peer_b.apply_and_persist(msg, &db);
    }

    assert!(!db.join("debug.log").exists());
    assert!(!db.join("keep.log").exists());
    assert!(!db.join("build/out.bin").exists());
    assert!(!db.join(IGNORE_FILE_NAME).exists());
    assert_eq!(std::fs::read_to_string(db.join("target/special.txt")).unwrap(), "special");

    std::fs::remove_dir_all(da).unwrap();
    std::fs::remove_dir_all(db).unwrap();
}

#[test]
fn inbound_ignored_messages_never_materialize_and_do_not_stall_hello() {
    let da = dir("filter-inbound-a");
    let db = dir("filter-inbound-b");

    write_file(&da, "ignored.log", b"noisy log\n");
    write_file(&da, "ok.md", b"# ok\n");

    let mut peer_a = TreePeer::new();
    peer_a.set_path_filter(PathFilter::allow_all());
    peer_a.seed(&da);

    let filter_b = PathFilter::from_config(&PathFilterConfig {
        exclude_patterns: vec!["*.log".to_string()],
        ..PathFilterConfig::default()
    });
    let mut peer_b = TreePeer::new();
    peer_b.set_path_filter(filter_b);
    peer_b.seed(&db);

    // Deliver all of Peer A's messages (including ignored.log) to Peer B.
    for msg in peer_a.full_state() {
        peer_b.apply_and_persist(msg, &db);
    }

    assert_eq!(std::fs::read_to_string(db.join("ok.md")).unwrap(), "# ok\n");
    assert!(!db.join("ignored.log").exists(), "ignored inbound path must never materialize");

    // Exchange Peer A's Hello with Peer B: Peer B must not consider itself behind on ignored.log.
    let hello_a = peer_a.hello();
    let cmp = peer_b
        .syncer()
        .compare_hello_in_mode(&hello_a, peer_b.sync_mode())
        .expect("Hello comparison must succeed");
    assert!(!cmp.we_ahead, "filtered-out remote path must not mark local peer ahead");
    assert!(!cmp.they_ahead, "filtered-out remote path must not mark remote peer ahead");

    // Peer B's SyncConfirmTracker must also report converged against Peer A's Hello.
    let peer_a_id = [1u8; 32];
    assert!(peer_b.observe_direct_hello(peer_a_id, &hello_a, 1_000));
    let snap = peer_b.confirm_snapshot();
    let peer_confirm = snap.peers.get(&peer_a_id).expect("peer confirmation entry");
    assert!(peer_confirm.all_local_synced);
    assert!(!peer_confirm.paths.contains_key("ignored.log"));

    std::fs::remove_dir_all(da).unwrap();
    std::fs::remove_dir_all(db).unwrap();
}

#[test]
fn no_default_ignore_syncs_target_but_never_internal_state() {
    let da = dir("filter-nodefault-a");
    let db = dir("filter-nodefault-b");

    write_file(&da, "target/out.bin", b"compiled-artifact");
    write_file(&da, ".riftpipe-host", b"secret-host-key");
    write_file(&da, ".riftpipe-state/db", b"internal-db");
    write_file(&da, ".x.riftpipe-tmp.1.0", b"partial-temp");

    let cfg = PathFilterConfig {
        no_default_ignore: true,
        ..PathFilterConfig::default()
    };
    let filter_a = load_path_filter(&da, &cfg);
    let filter_b = load_path_filter(&db, &cfg);

    let mut scanned = Vec::new();
    scan_files_filtered(&da, &filter_a, &mut scanned);
    assert_eq!(scanned, vec![da.join("target/out.bin")]);

    let mut peer_a = TreePeer::new();
    peer_a.set_path_filter(filter_a);
    peer_a.seed(&da);

    let mut peer_b = TreePeer::new();
    peer_b.set_path_filter(filter_b);
    peer_b.seed(&db);

    for msg in peer_a.full_state() {
        peer_b.apply_and_persist(msg, &db);
    }

    // Even if a malicious peer directly sends LWW messages for internal/temp paths, reject them.
    for forbidden in [".riftpipe-host", ".riftpipe-state/db", ".x.riftpipe-tmp.1.0"] {
        peer_b.apply_and_persist(
            SyncMsg::Lww {
                path: forbidden.to_string(),
                version: 1,
                bytes: b"injected".to_vec(),
            },
            &db,
        );
    }

    assert_eq!(std::fs::read(db.join("target/out.bin")).unwrap(), b"compiled-artifact");
    assert!(!db.join(".riftpipe-host").exists());
    assert!(!db.join(".riftpipe-state").exists());
    assert!(!db.join(".x.riftpipe-tmp.1.0").exists());

    std::fs::remove_dir_all(da).unwrap();
    std::fs::remove_dir_all(db).unwrap();
}

#[tokio::test]
async fn watcher_ignores_filtered_files() {
    let raw = dir("filter-watch");
    let d = prepare_dir(&raw).unwrap();
    std::fs::create_dir_all(d.join("node_modules")).unwrap();

    let filter = load_path_filter(&d, &PathFilterConfig::default());
    let (watcher, mut rx) = watch_target_filtered(&ContentTarget::Dir(d.clone()), filter);
    assert!(watcher.is_some(), "filesystem watcher must start on temp dir");

    // Let the OS watcher settle before writing.
    sleep(Duration::from_millis(100)).await;
    while rx.try_recv().is_ok() {}

    std::fs::write(d.join("node_modules/a.js"), b"ignored").unwrap();
    std::fs::write(d.join("ok.md"), b"# hello\n").unwrap();

    let mut saw_ok = false;
    let mut bad_paths: Vec<PathBuf> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Some(p)) => {
                if p.ends_with("ok.md") {
                    saw_ok = true;
                } else if p.to_string_lossy().contains("node_modules") {
                    bad_paths.push(p);
                }
            }
            Ok(None) => break,
            Err(_) if saw_ok => break,
            Err(_) => continue,
        }
    }

    assert!(saw_ok, "expected watcher event for ok.md");
    assert!(
        bad_paths.is_empty(),
        "watcher emitted events for filtered node_modules paths: {bad_paths:?}"
    );

    drop(watcher);
    std::fs::remove_dir_all(d).unwrap();
}
