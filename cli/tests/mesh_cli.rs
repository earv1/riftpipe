//! CLI-spawning integration tests for the gossip-mesh driver (`riftpipe connect`,
//! `riftpipe claim`, `riftpipe delegate-claim`, etc.). Pure library mesh tests live
//! in the workspace root `tests/mesh.rs`.

use std::path::PathBuf;
use std::time::Duration;

use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::{DiscoveryConfig, DiscoveryMode};
use riftpipe::sync::mesh::{load_or_create_host, load_peer_book, JoinOpts, MeshConn};
use riftpipe::sync::status::read_sync_status;
use riftpipe::sync::tree::TreePeer;
use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::security::identity::BoardBinding;

const BUDGET: Duration = Duration::from_secs(60);

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-mesh-cli-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn hex(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn wait_for(paths: &[PathBuf], what: &str) {
    tokio::time::timeout(BUDGET, async {
        while !paths.iter().all(|p| p.is_file()) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

fn no_discovery() -> DiscoveryConfig {
    DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), direct_dht: false }
}

async fn wait_book_addr(dh: &std::path::Path, topic: [u8; 32], what: &str) {
    let peers_file = dh.join(".riftpipe-peers");
    tokio::time::timeout(BUDGET, async {
        loop {
            let book = PeerBook::decode(topic, &std::fs::read(&peers_file).unwrap_or_default());
            if book.ids().first().is_some_and(|id| book.addr(*id).is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect(what);
}

async fn wait_state(dir: &std::path::Path, what: &str, pred: impl Fn(&serde_json::Value) -> bool) {
    tokio::time::timeout(BUDGET, async {
        loop {
            if riftpipe::sync::control::read_state(dir).is_some_and(|s| pred(&s)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// A host that CRASHES (a killed `connect --accept` process: no QUIC close, so
/// the joiner still holds the dead connection) and restarts within the idle
/// timeout. The restarted host re-dials the joiner, whose gossip silently swaps
/// the connection in (no NeighborDown/Up on the joiner). Up to iroh-gossip 0.101
/// hyparview's stale `pending_neighbor_requests` entry then suppressed the
/// joiner's `Neighbor` reply, so the host never got a NeighborUp and needed our
/// `SwapRejoin` workaround; since 0.102 the `Join` is answered, the host gets its
/// NeighborUp, and its `Hello` pulls the gap edits. The joiner and the restarted
/// host run with discovery off: the host reaches the joiner through its peer book.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_host_crash_restart_resyncs_gap_edits() {
    const RESTART_BUDGET: Duration = Duration::from_secs(90);

    let dh = dir("crash-host");
    let dj = dir("crash-joiner");
    std::fs::write(dh.join("a.md"), "# v1\n").unwrap();
    // The CLI loads this same identity + board secret from `<dh>/.riftpipe-host`.
    let host_file = load_or_create_host(&dh, false).unwrap();
    let sk = host_file.secret_key();
    let board = host_file.board;
    let topic = board.topic();

    let ticket_file = PathBuf::from(format!("{}.ticket", dh.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["connect", "--accept"])
        .arg(&dh)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn connect --accept");
    let ticket = tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok(t) = std::fs::read_to_string(&ticket_file) {
                if !t.trim().is_empty() {
                    return t.trim().to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("CLI host never wrote its ticket");
    let decoded = riftpipe::sync::mesh::decode_ticket(&ticket).unwrap();
    assert_eq!(decoded.board, board, "the CLI hosts the persisted board");
    let addr = decoded.addr;
    assert_eq!(addr.id, sk.public(), "the CLI uses the persisted identity");

    let (tx_j, mut rx_j) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dj_task = dj.clone();
    let joiner_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run_with(board, addr, no_discovery(), &dj_task, &mut peer, &mut rx_j, false)
            .await;
    });
    wait_for(&[dj.join("a.md")], "joiner gets the CLI host's tree").await;
    wait_book_addr(&dh, topic, "CLI host never noted the joiner's address in its PeerBook").await;

    // Crash: SIGKILL, no graceful close — the joiner keeps the dead connection.
    cli.kill().unwrap();
    let _ = cli.wait();
    let _ = std::fs::remove_file(&ticket_file);
    assert!(!riftpipe::sync::control::peer_running(&dh), "the killed CLI host left no peer lock held");

    std::fs::write(dj.join("a.md"), "# v1\ngap line\n").unwrap();
    tx_j.send(dj.join("a.md")).unwrap();
    std::fs::write(dj.join("gap.md"), "# gap\n").unwrap();
    tx_j.send(dj.join("gap.md")).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Restart well inside the joiner's QUIC idle timeout, same identity.
    let host2 = MeshConn::join_with(JoinOpts {
        board,
        bootstrap: None,
        secret_key: Some(sk),
        peers: load_peer_book(&dh, topic),
        discovery: no_discovery(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("host restart join");
    let (_tx_h2, mut rx_h2) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dh_task2 = dh.clone();
    let host_task2 = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(device_of(&dh_task2), false);
        let _ = riftpipe::sync::mesh::run(host2, &dh_task2, &mut peer, &mut rx_h2, false).await;
    });

    let (gap, a_path) = (dh.join("gap.md"), dh.join("a.md"));
    tokio::time::timeout(RESTART_BUDGET, async {
        while !(gap.is_file() && std::fs::read(&a_path).ok() == Some(b"# v1\ngap line\n".to_vec())) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("crash-restarted host never pulled the joiner's gap edits");

    host_task2.abort();
    joiner_task.abort();
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj).ok();
}

/// `connect --accept --restricted` on a dir that already hosted a board stops
/// before going online and keeps the old identity file untouched: a dir hosted by
/// an older build or hosted open has no auth state, so a restricted host refuses
/// to resume it.
#[test]
fn restricted_cli_host_without_persisted_auth_refuses_to_resume() {
    let d = dir("restricted-restart");
    let h1 = load_or_create_host(&d, false).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["connect", "--accept"])
        .arg(&d)
        .arg("--restricted")
        .output()
        .expect("run connect --accept --restricted");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("rerun with --new-board"), "refused with a hint, got: {stderr}");
    assert!(!stderr.contains("[mesh] host id"), "never went online: {stderr}");
    let h2 = load_or_create_host(&d, false).unwrap();
    assert_eq!(h2.sk, h1.sk, "the persisted identity is untouched");
    std::fs::remove_dir_all(&d).ok();
}

/// A spawned `riftpipe` CLI process, killed (SIGKILL) and reaped when dropped — so
/// a failed assertion or timeout never leaves it running.
struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run `riftpipe <args>` in the background, stderr to `log`.
fn spawn_cli(args: &[&std::ffi::OsStr], log: &std::path::Path) -> KillOnDrop {
    use std::process::{Command, Stdio};
    let child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(log).unwrap()))
        .spawn()
        .unwrap();
    KillOnDrop(child)
}

/// A per-test CLI log path, outside the synced dirs.
fn cli_log(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("riftpipe-mesh-{}-{tag}.log", std::process::id()))
}

/// Poll `ok` every `every` until it holds; panic after [`BUDGET`].
fn wait_until(what: &str, every: Duration, mut ok: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !ok() {
        assert!(start.elapsed() < BUDGET, "timed out waiting until {what}");
        std::thread::sleep(every);
    }
}

/// The device key a CLI peer persisted in `<dir>/.device` (a hex seed).
fn device_of(dir: &std::path::Path) -> riftpipe_core::security::identity::DeviceKey {
    let hex = std::fs::read_to_string(dir.join(".device")).unwrap();
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex.trim()[i * 2..i * 2 + 2], 16).unwrap();
    }
    riftpipe_core::security::identity::DeviceKey::from_seed(&seed)
}

const POLL: Duration = Duration::from_millis(100);

/// A `--restricted` CLI host restarted after a live revoke resumes the SAME board
/// from its persisted trust log + epochs: the revoke sticks (its replayed `--grant`
/// is skipped), and nothing is re-minted. Run 1 is SIGKILLed — there's no save at
/// exit, so the state on disk is what was saved when the revoke happened.
#[test]
fn restricted_cli_host_restart_resumes_and_keeps_a_live_revoke() {
    use riftpipe_core::security::identity::DeviceKey;

    let d = dir("restricted-resume");
    let x = hex(&DeviceKey::from_seed(&[77u8; 32]).id());
    let spawn = |log: &PathBuf| {
        spawn_cli(&["connect".as_ref(), "--accept".as_ref(), d.as_os_str(), "--restricted".as_ref(), "--grant".as_ref(), x.as_ref()], log)
    };
    let has_member = |id: &str| {
        riftpipe::sync::control::read_state(&d).is_some_and(|state| {
            state["members"].as_array().is_some_and(|a| a.iter().any(|m| m["device"].as_str() == Some(id)))
        })
    };

    let (log1, log2) = (cli_log("rr-run1"), cli_log("rr-run2"));
    let run1 = spawn(&log1);
    wait_until("the --grant is applied", POLL, || has_member(&x));
    // x never sent a join request, so it isn't wrapped into epoch 1: the revoke
    // needs no rotation. The control file is tailed from its length when the run
    // loop opens it (just after the first state write), so re-append until seen.
    let mut last_append: Option<std::time::Instant> = None;
    wait_until("the live revoke is applied", POLL, || {
        if last_append.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            riftpipe::sync::control::append(&d, "revoke", &x).unwrap();
            last_append = Some(std::time::Instant::now());
        }
        riftpipe::sync::control::read_state(&d).is_some() && !has_member(&x)
    });

    let h = load_or_create_host(&d, false).unwrap();
    let p = riftpipe::security::auth_store::auth_path(&d, &h.board.topic());
    assert!(p.is_file(), "the host persisted its trust log + epochs");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600, "auth.state is owner-only");
    }
    drop(run1);
    riftpipe::sync::control::remove_state(&d);

    let run2 = spawn(&log2);
    wait_until("the restarted host is running", POLL, || riftpipe::sync::control::read_state(&d).is_some());
    let out2 = std::fs::read_to_string(&log2).unwrap();
    assert!(out2.contains("[auth] restored"), "restored its trust log + epochs: {out2}");
    assert!(out2.contains(&format!("--grant {x} skipped")), "the replayed --grant is skipped: {out2}");
    assert!(!out2.contains("rerun with --new-board"), "resumed, not refused: {out2}");
    assert!(!out2.contains("rotated to epoch"), "no re-mint: {out2}");
    assert!(!has_member(&x), "the live revoke sticks across the restart");
    let state = riftpipe::sync::control::read_state(&d).unwrap();
    assert_eq!(state["epoch"], 1, "still epoch 1: {state}");

    drop(run2);
    std::fs::remove_dir_all(&d).ok();
    std::fs::remove_file(&log1).ok();
    std::fs::remove_file(&log2).ok();
}

/// A first `--restricted` host run killed while going online (its `.riftpipe-host`
/// already written, the mesh loop not started) has saved its genesis, so the next
/// start resumes instead of refusing with `rerun with --new-board`.
#[test]
fn restricted_cli_host_killed_before_its_mesh_loop_still_resumes() {
    let d = dir("restricted-firstrun");
    let args = ["connect".as_ref(), "--accept".as_ref(), d.as_os_str(), "--restricted".as_ref()];
    let (log1, log2) = (cli_log("fr-run1"), cli_log("fr-run2"));

    let run1 = spawn_cli(&args, &log1);
    // Printed right after the auth setup (and its save), before going online.
    wait_until("the auth setup ran", Duration::from_millis(10), || {
        std::fs::read_to_string(&log1).is_ok_and(|l| l.contains("[auth] restricted mode"))
    });
    drop(run1);
    let out1 = std::fs::read_to_string(&log1).unwrap();
    assert!(!out1.contains("rotated to epoch"), "killed before the mesh loop's startup: {out1}");

    let h = load_or_create_host(&d, false).unwrap();
    let board = h.board.topic();
    let p = riftpipe::security::auth_store::auth_path(&d, &board);
    match riftpipe::security::auth_store::load(&p, &board, &device_of(&d)) {
        riftpipe::security::auth_store::Loaded::Found(s) => {
            assert_eq!((s.trust.len(), s.epochs.len()), (1, 0), "the genesis, saved before going online")
        }
        other => panic!("no auth state after the first run: {other:?}"),
    }

    let _run2 = spawn_cli(&args, &log2);
    wait_until("the restarted host is running", POLL, || riftpipe::sync::control::read_state(&d).is_some());
    let out2 = std::fs::read_to_string(&log2).unwrap();
    assert!(!out2.contains("rerun with --new-board"), "resumed, not refused: {out2}");
    assert!(out2.contains("[auth] restored 1 trust entries and 0 epoch announces"), "{out2}");
    assert!(out2.contains("rotated to epoch 1"), "epoch 1 is minted on the resumed run: {out2}");

    drop(_run2);
    std::fs::remove_dir_all(&d).ok();
    std::fs::remove_file(&log1).ok();
    std::fs::remove_file(&log2).ok();
}

/// The CLI joiner path: a granted `--restricted` joiner persists the board's trust
/// log + epochs, restores them on restart, and on a corrupt `auth.state` warns,
/// relearns from the board, and overwrites the bad file with its next save.
#[test]
fn restricted_cli_joiner_restores_and_replaces_a_corrupt_state() {
    use riftpipe::security::auth_store::{auth_path, load, Loaded};
    use riftpipe_core::security::identity::DeviceKey;

    let (dh, dj) = (dir("rj-host"), dir("rj-joiner"));
    let seed = [88u8; 32];
    std::fs::write(dj.join(".device"), hex(&seed)).unwrap();
    let j_key = DeviceKey::from_seed(&seed);
    let j_id = hex(&j_key.id());
    std::fs::write(dh.join("secret.txt"), "members only").unwrap();

    let ticket_file = PathBuf::from(format!("{}.ticket", dh.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let logs = [cli_log("rj-host"), cli_log("rj-j1"), cli_log("rj-j2"), cli_log("rj-j3")];
    let _host = spawn_cli(
        &["connect".as_ref(), "--accept".as_ref(), dh.as_os_str(), "--restricted".as_ref(), "--grant".as_ref(), j_id.as_ref()],
        &logs[0],
    );
    wait_until("the host printed its ticket", POLL, || ticket_file.is_file());
    let ticket = std::fs::read_to_string(&ticket_file).unwrap();
    let h = load_or_create_host(&dh, false).unwrap();
    let board = h.board.topic();
    let path = auth_path(&dj, &board);
    let joiner = |log: &PathBuf| {
        spawn_cli(&["connect".as_ref(), ticket.trim().as_ref(), dj.as_os_str(), "--restricted".as_ref()], log)
    };
    let can_read = || {
        riftpipe::sync::control::read_state(&dj).is_some_and(|s| s["canRead"] == true && s["epoch"].as_u64() >= Some(1))
    };

    let j1 = joiner(&logs[1]);
    wait_until("the granted joiner reads the board", POLL, || dj.join("secret.txt").is_file());
    assert!(matches!(load(&path, &board, &j_key), Loaded::Found(s) if !s.epochs.is_empty()), "the joiner persisted");
    drop(j1);
    riftpipe::sync::control::remove_state(&dj);

    let j2 = joiner(&logs[2]);
    wait_until("the restarted joiner can read", POLL, can_read);
    let out2 = std::fs::read_to_string(&logs[2]).unwrap();
    assert!(out2.contains("[auth] restored"), "restored on restart: {out2}");
    assert!(!out2.contains("and 0 epoch announces"), "its epochs came back too: {out2}");
    drop(j2);
    riftpipe::sync::control::remove_state(&dj);

    let mut bytes = std::fs::read(&path).unwrap();
    bytes[5] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(load(&path, &board, &j_key), Loaded::Corrupt(_)));
    let j3 = joiner(&logs[3]);
    wait_until("the corrupt auth.state is replaced by a valid save", POLL, || {
        matches!(load(&path, &board, &j_key), Loaded::Found(s) if !s.epochs.is_empty())
    });
    wait_until("the joiner relearned the board", POLL, can_read);
    let out3 = std::fs::read_to_string(&logs[3]).unwrap();
    assert!(out3.contains("[auth] ignoring the persisted trust log/epochs"), "warned: {out3}");
    assert!(!out3.contains("[auth] restored"), "nothing restored from the bad file: {out3}");

    drop(j3);
    drop(_host);
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj).ok();
    let _ = std::fs::remove_file(&ticket_file);
    for l in &logs {
        std::fs::remove_file(l).ok();
    }
}


/// `connect --discovery dht`: after the CLI host exits, a new CLI joiner holding
/// only its (now dead) ticket finds an earlier joiner through the board record
/// on a local pkarr relay — and gets the host's file from it.
#[test]
fn cli_dht_discovery_finds_a_peer_after_the_host_exits() {
    let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    // No --direct-dht: the BitTorrent DHT is opt-in, so this stays on the local relay only.
    let flags: [&std::ffi::OsStr; 4] =
        ["--discovery".as_ref(), "dht".as_ref(), "--pkarr-relay".as_ref(), relay.url().as_ref()];
    let dh = dir("cdd-host");
    let dj1 = dir("cdd-j1");
    let dj2 = dir("cdd-j2");
    std::fs::write(dh.join("a.md"), "# from the CLI host\n").unwrap();
    let ticket_file = PathBuf::from(format!("{}.ticket", dh.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let logs = [cli_log("cdd-host"), cli_log("cdd-j1"), cli_log("cdd-j2")];

    let host = spawn_cli(&["connect".as_ref(), "--accept".as_ref(), dh.as_os_str()].iter().chain(&flags).copied().collect::<Vec<_>>(), &logs[0]);
    wait_until("the host printed its ticket", POLL, || {
        std::fs::read_to_string(&ticket_file).is_ok_and(|t| !t.trim().is_empty())
    });
    let ticket = std::fs::read_to_string(&ticket_file).unwrap();

    let joiner = |dj: &PathBuf, log: &PathBuf| {
        let args: Vec<&std::ffi::OsStr> =
            ["connect".as_ref(), ticket.trim().as_ref(), dj.as_os_str()].into_iter().chain(flags).collect();
        spawn_cli(&args, log)
    };
    let _j1 = joiner(&dj1, &logs[1]);
    wait_until("j1 gets a.md from the host", POLL, || dj1.join("a.md").is_file());
    wait_until("j1 published itself into the board record", POLL, || {
        std::fs::read_to_string(&logs[1]).is_ok_and(|l| l.contains("[rendezvous] published board record"))
    });

    drop(host);
    std::thread::sleep(Duration::from_secs(1));

    let _j2 = joiner(&dj2, &logs[2]);
    wait_until("j2 gets a.md from j1 (found via the board record)", POLL, || dj2.join("a.md").is_file());
    let out2 = std::fs::read_to_string(&logs[2]).unwrap();
    assert!(out2.contains("[rendezvous] found"), "j2 resolved the board record: {out2}");
    assert!(
        out2.contains("board record via 1 pkarr relay(s)\n") && !out2.contains("BitTorrent DHT"),
        "the direct DHT stays off unless --direct-dht: {out2}"
    );
    assert_eq!(std::fs::read(dj2.join("a.md")).unwrap(), b"# from the CLI host\n");

    for d in [&dh, &dj1, &dj2] {
        std::fs::remove_dir_all(d).ok();
    }
    let _ = std::fs::remove_file(&ticket_file);
    for l in &logs {
        std::fs::remove_file(l).ok();
    }
}

/// A typo'd `--discovery` fails fast (exit 2) before anything binds.
#[test]
fn cli_rejects_an_unknown_discovery_mode() {
    let d = dir("cdd-bogus");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["connect".as_ref(), "--accept".as_ref(), d.as_os_str(), "--discovery".as_ref(), "bogus".as_ref()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "exits non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown --discovery"), "says why: {err}");
    assert!(!d.join(".riftpipe-host").exists() && !d.join(".riftpipe-host.v2").exists(), "nothing was hosted");
    std::fs::remove_dir_all(&d).ok();
}

/// Run `riftpipe <args>` in the background with stdout AND stderr into `log`: everything
/// the process shows, as a pod log or a service journal keeps it.
fn spawn_cli_all_output(args: &[&std::ffi::OsStr], log: &std::path::Path) -> KillOnDrop {
    use std::process::{Command, Stdio};
    let file = std::fs::File::create(log).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(args)
        .stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::from(file))
        .spawn()
        .unwrap();
    KillOnDrop(child)
}

/// No 16-hex run of the ticket's board secret (its first 64 hex) appears in `text`.
fn assert_no_board_secret(text: &str, ticket: &str, what: &str) {
    let body = ticket.trim().strip_prefix("t2.").unwrap_or(ticket.trim());
    for start in 0..=body.len() - 16 {
        assert!(!text.contains(&body[start..start + 16]), "{what} shows the board secret: {text}");
    }
}

/// A CLI host and a CLI joiner log the board's fingerprint and the host id, never the
/// ticket: it holds the board secret, and their output is a log (hal's pod log). The
/// ticket is in `<dir>.ticket`; `--print-ticket` prints it on request.
#[test]
fn cli_host_and_joiner_never_log_the_ticket() {
    let (dh, dj) = (dir("nolog-host"), dir("nolog-joiner"));
    std::fs::write(dh.join("a.md"), "# hosted\n").unwrap();
    let ticket_file = PathBuf::from(format!("{}.ticket", dh.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let logs = [cli_log("nolog-host"), cli_log("nolog-joiner"), cli_log("nolog-print")];

    let host = spawn_cli_all_output(&["connect".as_ref(), "--accept".as_ref(), dh.as_os_str()], &logs[0]);
    wait_until("the host wrote its ticket", POLL, || {
        std::fs::read_to_string(&ticket_file).is_ok_and(|t| !t.trim().is_empty())
    });
    let ticket = std::fs::read_to_string(&ticket_file).unwrap().trim().to_string();
    let h = load_or_create_host(&dh, false).unwrap();
    let decoded = riftpipe::sync::mesh::decode_ticket(&ticket).expect("decode ticket");
    assert!(ticket.starts_with("t2."), "new host uses t2. ticket: {ticket}");
    assert_eq!(decoded.board, h.board, "a ticket carries its host's board secret");
    let fp = riftpipe::sync::mesh::board_fingerprint(&h.board);

    let joiner = spawn_cli_all_output(&["connect".as_ref(), ticket.as_ref(), dj.as_os_str()], &logs[1]);
    wait_until("the joiner synced a.md", POLL, || dj.join("a.md").is_file());
    wait_until("the host saw the joiner", POLL, || {
        std::fs::read_to_string(&logs[0]).is_ok_and(|l| l.contains("[mesh] neighbor up"))
    });
    drop(joiner);
    drop(host);

    let (host_log, joiner_log) = (std::fs::read_to_string(&logs[0]).unwrap(), std::fs::read_to_string(&logs[1]).unwrap());
    assert_no_board_secret(&host_log, &ticket, "the host's output");
    assert_no_board_secret(&joiner_log, &ticket, "the joiner's output");
    assert!(host_log.contains(&format!("(board {fp})")), "the host names the board by fingerprint: {host_log}");
    assert!(host_log.contains(&ticket_file.display().to_string()), "the host says where the ticket is: {host_log}");
    assert!(joiner_log.contains(&format!("joining sealed board {fp} (host")), "the joiner names the board by fingerprint: {joiner_log}");

    // --print-ticket: the explicit request still prints it.
    let printer = spawn_cli_all_output(&["connect".as_ref(), "--accept".as_ref(), dh.as_os_str(), "--print-ticket".as_ref()], &logs[2]);
    wait_until("--print-ticket printed the ticket", POLL, || {
        std::fs::read_to_string(&logs[2]).is_ok_and(|l| l.contains(&ticket[..48.min(ticket.len())]))
    });
    drop(printer);

    for d in [&dh, &dj] {
        std::fs::remove_dir_all(d).ok();
    }
    let _ = std::fs::remove_file(&ticket_file);
    for l in &logs {
        std::fs::remove_file(l).ok();
    }
}


/// An open v2 CLI host delegates claim rights to peer B; B claims via `BoundGenesis { delegation }`,
/// both third peer C and open host A accept B as founder, and A restores B on restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_bound_delegated_claim_accepted_and_persisted_on_open_host() {
    use riftpipe::security::auth_store::{auth_path, load, Loaded};
    use riftpipe_core::security::identity::{ClaimDelegation, DeviceKey, TrustLog};

    let (da, db, dc) = (dir("cb-del-a"), dir("cb-del-b"), dir("cb-del-c"));
    let ticket_file = PathBuf::from(format!("{}.ticket", da.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let logs = [cli_log("cb-del-a1"), cli_log("cb-del-a2")];

    let host1 = spawn_cli(&["connect".as_ref(), "--accept".as_ref(), da.as_os_str()], &logs[0]);
    wait_until("open v2 CLI host wrote ticket", POLL, || {
        std::fs::read_to_string(&ticket_file).is_ok_and(|t| !t.trim().is_empty())
            && riftpipe::sync::control::read_state(&da).is_some()
    });
    let ticket = std::fs::read_to_string(&ticket_file).unwrap().trim().to_string();
    assert!(ticket.starts_with("t2."), "open v2 CLI host emits t2. ticket: {ticket}");
    let decoded = riftpipe::sync::mesh::decode_ticket(&ticket).expect("decode ticket");
    let board = decoded.board;
    let topic = board.topic();
    let binding = BoardBinding::from_secret(&board);
    let a_addr = decoded.addr;

    let b_key = DeviceKey::from_seed(&[112u8; 32]);
    let b_id = b_key.id();
    let b_hex = hex(&b_id);
    let c_key = DeviceKey::from_seed(&[113u8; 32]);

    let del_out = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["delegate-claim", da.to_str().unwrap(), &b_hex])
        .output()
        .expect("run delegate-claim");
    assert!(
        del_out.status.success(),
        "delegate-claim failed: {}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    let tok = String::from_utf8_lossy(&del_out.stdout).trim().to_string();
    assert!(tok.starts_with("d1."), "expected d1. token: {tok}");
    let delegation = ClaimDelegation::decode_token(&tok).expect("valid delegation token");

    let (_tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (dc_task, a_addr_c) = (dc.clone(), a_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(c_key, true);
        let _ = riftpipe::sync::mesh::join_and_run(board, a_addr_c, &dc_task, &mut peer, &mut rx_c, false).await;
    });
    wait_until("C connected to A", POLL, || read_sync_status(&dc).is_some_and(|st| st.peers >= 1));

    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let db_task = db.clone();
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_board(binding);
        peer.set_identity(b_key, true);
        let gen = peer.make_genesis(Some(delegation)).expect("delegated BoundGenesis");
        assert!(peer.add_trust(gen));
        let _ = riftpipe::sync::mesh::join_and_run(board, a_addr, &db_task, &mut peer, &mut rx_b, false).await;
    });

    let is_founder_b = |s: &serde_json::Value| {
        s["members"]
            .as_array()
            .is_some_and(|m| m.iter().any(|e| e["device"] == b_hex.as_str() && e["founder"] == true))
    };
    wait_state(&dc, "third peer C accepts B as founder", is_founder_b).await;
    wait_state(&da, "open host A accepts B as founder", is_founder_b).await;

    let a_dev = device_of(&da);
    wait_until("host A persisted B's founder entry in auth.state", POLL, || {
        let Loaded::Found(s) = load(&auth_path(&da, &topic), &topic, &a_dev) else {
            return false;
        };
        let mut log = TrustLog::new();
        log.set_board(binding);
        for e in s.trust {
            let _ = log.apply(e);
        }
        log.founder() == Some(b_id)
    });

    b_task.abort();
    c_task.abort();
    drop(host1);
    wait_until("host 1 stopped cleanly", POLL, || !riftpipe::sync::control::peer_running(&da));

    let _host2 = spawn_cli(&["connect".as_ref(), "--accept".as_ref(), da.as_os_str()], &logs[1]);
    wait_state(&da, "restarted host A restores B as founder from auth.state", is_founder_b).await;

    drop(_host2);
    for d in [&da, &db, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
    let _ = std::fs::remove_file(&ticket_file);
    for l in &logs {
        std::fs::remove_file(l).ok();
    }
}

/// Delegating to B then running `claim --force` cancels the unused delegation on creator host A,
/// raises `auth_mark` in `.riftpipe-host.v2`, and ensures peer C rejects B's later delegated claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_bound_claim_force_cancels_unused_delegation() {
    use riftpipe_core::security::identity::{ClaimDelegation, DeviceKey};
    use riftpipe_core::sync::MeshMsg;

    let (da, dc) = (dir("cb-force-a"), dir("cb-force-c"));
    let ticket_file = PathBuf::from(format!("{}.ticket", da.display()));
    let _ = std::fs::remove_file(&ticket_file);
    let log_a = cli_log("cb-force-a");

    let _host = spawn_cli(&["connect".as_ref(), "--accept".as_ref(), da.as_os_str()], &log_a);
    wait_until("open v2 CLI host wrote ticket", POLL, || {
        std::fs::read_to_string(&ticket_file).is_ok_and(|t| !t.trim().is_empty())
            && riftpipe::sync::control::read_state(&da).is_some()
    });
    let ticket = std::fs::read_to_string(&ticket_file).unwrap().trim().to_string();
    let decoded = riftpipe::sync::mesh::decode_ticket(&ticket).expect("decode ticket");
    let board = decoded.board;
    let topic = board.topic();
    let a_addr = decoded.addr;
    let a_id = device_of(&da).id();
    let a_hex = hex(&a_id);

    let b_key = DeviceKey::from_seed(&[122u8; 32]);
    let b_hex = hex(&b_key.id());
    let c_key = DeviceKey::from_seed(&[123u8; 32]);

    let del_out = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["delegate-claim", da.to_str().unwrap(), &b_hex])
        .output()
        .expect("run delegate-claim");
    assert!(del_out.status.success());
    let tok = String::from_utf8_lossy(&del_out.stdout).trim().to_string();
    let delegation = ClaimDelegation::decode_token(&tok).expect("d1 token");

    let no_force = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["claim", da.to_str().unwrap()])
        .output()
        .expect("run claim without --force");
    assert!(!no_force.status.success(), "claim without --force must refuse when delegation is active");

    let forced = std::process::Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["claim", da.to_str().unwrap(), "--force"])
        .output()
        .expect("run claim --force");
    assert!(
        forced.status.success(),
        "claim --force failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );

    wait_until("auth_mark raised and delegated cleared in .riftpipe-host.v2", POLL, || {
        riftpipe::sync::mesh::read_auth_mark(&da) > 0
            && riftpipe::sync::mesh::read_host(&da).ok().flatten().is_some_and(|h| h.delegated.is_none())
    });

    let (_tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (dc_task, a_addr_c) = (dc.clone(), a_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(c_key, true);
        let _ = riftpipe::sync::mesh::join_and_run(board, a_addr_c, &dc_task, &mut peer, &mut rx_c, false).await;
    });
    let is_founder_a = |s: &serde_json::Value| {
        s["members"]
            .as_array()
            .is_some_and(|m| m.iter().any(|e| e["device"] == a_hex.as_str() && e["founder"] == true))
    };
    wait_state(&dc, "third peer C accepts A as founder", is_founder_a).await;

    let b_conn = MeshConn::join(board, Some(a_addr)).await.expect("B join");
    b_conn
        .broadcast_for_test(&MeshMsg::Trust(b_key.bound_genesis(&topic, Some(delegation))))
        .await
        .expect("B sends stale delegated BoundGenesis");
    tokio::time::sleep(Duration::from_secs(2)).await;

    let c_state = riftpipe::sync::control::read_state(&dc).expect("C auth state");
    assert!(is_founder_a(&c_state), "A stays founder: {c_state}");
    assert!(
        !c_state["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["device"] == b_hex.as_str()),
        "B's canceled delegated claim must be rejected: {c_state}"
    );

    c_task.abort();
    let _ = b_conn.endpoint().close().await;
    drop(_host);
    for d in [&da, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
    let _ = std::fs::remove_file(&ticket_file);
    std::fs::remove_file(&log_a).ok();
}

