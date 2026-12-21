//! `riftpipe boards <list|host|join|remove|link>`: CLI integration tests.

use std::path::{Path, PathBuf};
use std::process::Command;

use riftpipe::boards::list::fallback_slug;
use riftpipe::boards::meta::read_name;
use riftpipe::sync::mesh::encode_ticket;
use riftpipe_core::security::crypto::topic_from_secret;
use riftpipe_core::security::crypto::BoardSecret;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-boards-cli-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// No 64-char run of `ticket` (its board secret is the first 64 hex) appears in `text`.
fn assert_no_plaintext_ticket(text: &str, ticket: &str) {
    assert!(ticket.len() >= 64);
    for start in 0..=ticket.len() - 64 {
        assert!(!text.contains(&ticket[start..start + 64]), "plaintext ticket run at {start}");
    }
}

fn boards(cfg: &Path, root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .arg("boards")
        .args(args)
        .env("RIFTPIPE_CONFIG_DIR", cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", root)
        .output()
        .unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

#[test]
fn boards_host_initializes_board_md_without_overwriting_existing_columns() {
    let base = temp_dir("board-md");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(root.join("existing")).unwrap();
    let custom = "# Custom\n\n- Backlog\n- Done\n\nrepo: owner/repo\n";
    std::fs::write(root.join("existing/board.md"), custom).unwrap();

    let (_, err, code) = boards(&cfg, &root, &["host", "fresh", "--name", "My Board"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(
        std::fs::read_to_string(root.join("fresh/board.md")).unwrap(),
        "# My Board\n\n- Todo\n- Doing\n- Done\n",
    );
    let (_, err, code) = boards(&cfg, &root, &["host", "existing"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(std::fs::read_to_string(root.join("existing/board.md")).unwrap(), custom);

    let legacy = root.join("legacy");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("riftpipe-board.toml"), "name = \"Kept Name\"\n").unwrap();
    let (_, err, code) = boards(&cfg, &root, &["host", "legacy", "--name", "Ignored Name"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(
        std::fs::read_to_string(legacy.join("board.md")).unwrap(),
        "# Kept Name\n\n- Todo\n- Doing\n- Done\n",
    );
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn boards_list_host_join_remove_link() {
    let base = temp_dir("flow");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();

    // Empty list -> stderr hint, exit 0
    let (out, err, code) = boards(&cfg, &root, &["list"]);
    assert_eq!(code, Some(0));
    assert!(out.is_empty());
    assert!(err.contains("no boards on this device yet"));

    // host alpha --name "Alpha One"
    let (out, err, code) = boards(&cfg, &root, &["host", "alpha", "--name", "Alpha One"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("hosting board “alpha”"));
    assert_eq!(read_name(&root.join("alpha")).as_deref(), Some("Alpha One"));
    assert!(root.join("alpha/.riftpipe-host.v2").is_file());
    // A managed board's host file is sealed under the device master key (File backend here).
    assert!(root.join("alpha/.riftpipe-sealed").is_file());
    let host_text = std::fs::read_to_string(root.join("alpha/.riftpipe-host.v2")).unwrap();
    assert!(host_text.starts_with("rpsealed1:"), "host file not sealed");
    assert!(cfg.join("keys/master").is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(cfg.join("boards.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // list prints a line starting alpha containing "Alpha One  host"
    let (out, _, code) = boards(&cfg, &root, &["list"]);
    assert_eq!(code, Some(0));
    assert!(
        out.lines()
            .any(|l| l.starts_with("alpha") && l.contains("Alpha One  host")),
        "unexpected list output: {out:?}"
    );

    // host alpha again -> exit 1
    let (_, _, code) = boards(&cfg, &root, &["host", "alpha"]);
    assert_eq!(code, Some(1));

    // host link before boards run -> exit 1
    let (_, err, code) = boards(&cfg, &root, &["link", "alpha"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("no ticket yet"));

    // join with a ticket built by encode_ticket
    let secret = [7u8; 32];
    let addr = iroh::EndpointAddr::new(iroh::SecretKey::generate().public());
    let ticket = encode_ticket(&BoardSecret::Legacy(secret), &addr, &[]);
    let url = format!("https://x/?b=client-x#{ticket}");
    let (out, err, code) = boards(&cfg, &root, &["join", &url]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("joined board “client-x”"));
    assert!(root.join("client-x").is_dir());
    assert!(root.join("client-x/.riftpipe-sealed").is_file());
    // The join link is stored sealed: no 64-hex run of the ticket in boards.toml.
    let list_text = std::fs::read_to_string(cfg.join("boards.toml")).unwrap();
    assert_no_plaintext_ticket(&list_text, &ticket);
    let list = riftpipe::boards::list::BoardList::load(&cfg.join("boards.toml")).unwrap();
    assert!(list.get("client-x").unwrap().link.as_deref().unwrap().starts_with("rpsealed1:"));

    // same link again with --as other -> exit 1
    let (_, err, code) = boards(&cfg, &root, &["join", &url, "--as", "other"]);
    assert_eq!(code, Some(1));
    assert!(
        err.contains("already on this device as “client-x”"),
        "stderr: {err}"
    );

    // join without ?b= -> slug board-<8 hex>
    let secret2 = [9u8; 32];
    let addr2 = iroh::EndpointAddr::new(iroh::SecretKey::generate().public());
    let ticket2 = encode_ticket(&BoardSecret::Legacy(secret2), &addr2, &[]);
    let expected_slug = fallback_slug(&topic_from_secret(&secret2));
    assert!(expected_slug.starts_with("board-") && expected_slug.len() == 14);
    let (out, err, code) = boards(&cfg, &root, &["join", &ticket2]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains(&format!("joined board “{expected_slug}”")));

    // link client-x --web https://w/ prints https://w/?b=client-x#<ticket>
    let (out, err, code) = boards(&cfg, &root, &["link", "client-x", "--web", "https://w/"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(out.trim(), format!("https://w/?b=client-x#{ticket}"));

    // remove client-x keeps root/client-x/
    let (out, err, code) = boards(&cfg, &root, &["remove", "client-x"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("removed “client-x”"));
    assert!(root.join("client-x").is_dir());

    // invalid slug / invalid link / unknown remove
    assert_eq!(boards(&cfg, &root, &["host", "-bad"]).2, Some(2));
    assert_eq!(boards(&cfg, &root, &["join", "not-a-ticket"]).2, Some(2));
    assert_eq!(boards(&cfg, &root, &["remove", "client-x"]).2, Some(1));
    assert_eq!(boards(&cfg, &root, &["unknown-verb"]).2, Some(2));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn boards_flag_validation_trailing_slashes_and_concurrent_hosts() {
    let base = temp_dir("strict");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();

    // host --restricted specifically errors "use --access restricted"
    let (_, err, code) = boards(&cfg, &root, &["host", "alpha", "--restricted"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("use --access restricted"), "stderr: {err}");

    // Per-verb flag rejection names both the flag and the verb
    for (args, verb, flag) in [
        (&["host", "alpha", "--json"][..], "host", "--json"),
        (&["join", "x", "--access", "editor"][..], "join", "--access"),
        (&["list", "--dir", "/tmp"][..], "list", "--dir"),
        (&["remove", "alpha", "--web", "https://w"][..], "remove", "--web"),
        (&["link", "alpha", "--name", "A"][..], "link", "--name"),
        (&["status", "--dir", "/tmp"][..], "status", "--dir"),
    ] {
        let (_, err, code) = boards(&cfg, &root, args);
        assert_eq!(code, Some(2), "args={args:?} stderr={err}");
        assert!(err.contains(verb) && err.contains(flag), "args={args:?} stderr={err}");
    }

    // Trailing slash on --dir is stripped so sidecar is <dir>.ticket, not <dir>/.ticket
    let trailing = format!("{}/", base.join("slashed").display());
    let (_, err, code) = boards(&cfg, &root, &["host", "slashed", "--dir", &trailing]);
    assert_eq!(code, Some(0), "stderr: {err}");
    std::fs::write(base.join("slashed.ticket"), "my-sidecar-ticket\n").unwrap();
    let (out, err, code) = boards(&cfg, &root, &["link", "slashed"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(out.trim(), "my-sidecar-ticket");

    // Relative RIFTPIPE_BOARDS_DIR is absolutized in boards.toml
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "host", "relboard"])
        .current_dir(&base)
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", "rel-boards/")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let list = riftpipe::boards::list::BoardList::load(&cfg.join("boards.toml")).unwrap();
    let rel_entry = list.get("relboard").unwrap();
    assert!(rel_entry.dir.is_absolute(), "expected absolute dir: {:?}", rel_entry.dir);
    assert_eq!(rel_entry.dir, base.join("rel-boards/relboard"));

    // Concurrent host invocations do not lose updates
    let mut children = Vec::new();
    for i in 0..4 {
        let slug = format!("conc-{i}");
        let child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
            .args(["boards", "host", &slug])
            .env("RIFTPIPE_CONFIG_DIR", &cfg)
            .env("RIFTPIPE_KEYSTORE", "file")
            .env("RIFTPIPE_BOARDS_DIR", &root)
            .spawn()
            .unwrap();
        children.push((slug, child));
    }
    for (slug, mut child) in children {
        let st = child.wait().unwrap();
        assert_eq!(st.code(), Some(0), "concurrent host {slug} failed");
    }
    let list = riftpipe::boards::list::BoardList::load(&cfg.join("boards.toml")).unwrap();
    for i in 0..4 {
        assert!(list.get(&format!("conc-{i}")).is_some(), "missing conc-{i}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn boards_run_seeds_missing_host_board_md_without_overwriting_custom_columns() {
    let base = temp_dir("run-board-md");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    let legacy = root.join("legacy/board.md");
    let existing = root.join("custom/board.md");
    let custom = "# Custom\n\n- Backlog\n- Done\n\nrepo: owner/repo\n";
    // Register custom first so boards run prepares it before restoring legacy/board.md.
    for (slug, name) in [("custom", "Custom"), ("legacy", "Kept Name")] {
        let (_, err, code) = boards(&cfg, &root, &["host", slug, "--name", name]);
        assert_eq!(code, Some(0), "stderr: {err}");
    }
    std::fs::remove_file(&legacy).unwrap();
    std::fs::write(&existing, custom).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        // Seeding does not need a relay. Don't contact n0 if the mesh starts before we stop.
        .env("RIFTPIPE_IROH_RELAY", "http://127.0.0.1:9")
        .env_remove("RIFTPIPE_IROH_PKARR")
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    // create_new may make the file visible just before write_all fills it.
    while !std::fs::metadata(&legacy).is_ok_and(|meta| meta.len() > 0)
        && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = child.kill();
    child.wait().unwrap();

    let restored = std::fs::read_to_string(&legacy);
    let preserved = std::fs::read_to_string(&existing);
    std::fs::remove_dir_all(base).unwrap();
    assert_eq!(
        restored.as_ref().map(String::as_str).ok(),
        Some("# Kept Name\n\n- Todo\n- Doing\n- Done\n"),
        "boards run must restore a missing host board.md: {restored:?}",
    );
    assert_eq!(preserved.unwrap(), custom);
}

#[test]
#[ignore = "binds iroh endpoints; run by hand"]
fn run_syncs_every_board() {
    let base = temp_dir("run");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();

    let (_, err, code) = boards(&cfg, &root, &["host", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let (_, err, code) = boards(&cfg, &root, &["host", "b"]);
    assert_eq!(code, Some(0), "stderr: {err}");

    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .spawn()
        .unwrap();

    let status_path = cfg.join(riftpipe::boards::run::RUN_STATUS_FILE);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&status_path) {
            if let Ok(st) = serde_json::from_str::<riftpipe::boards::run::RunStatus>(&text) {
                let a_ok = st.boards.get("a").map(|b| b.state.as_str()) == Some("running");
                let b_ok = st.boards.get("b").map(|b| b.state.as_str()) == Some("running");
                if a_ok
                    && b_ok
                    && root.join("a.ticket").is_file()
                    && root.join("b.ticket").is_file()
                {
                    ready = true;
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        panic!("boards run did not bring a and b to running with tickets within 30 s");
    }

    let (out, err, code) = boards(&cfg, &root, &["status"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("a") && out.contains("b"), "stdout: {out:?}");
    assert_eq!(boards(&cfg, &root, &["alive", "a"]).2, Some(0), "a's peer holds its lock");
    assert_eq!(boards(&cfg, &root, &["alive", "b"]).2, Some(0), "b's peer holds its lock");

    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(boards(&cfg, &root, &["alive", "a"]).2, Some(1), "killed: a's lock is released");
    let _ = std::fs::remove_dir_all(&base);
}

/// `boards alive` (the k8s probe): exit 0 while `boards run` holds its lock, 1 once it's killed;
/// `boards status` calls the leftover status file stale, and a second run is refused meanwhile.
/// The status file is written once at start and not again while idle.
#[test]
fn alive_follows_the_boards_run_lock() {
    let base = temp_dir("alive-run");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    assert_eq!(boards(&cfg, &root, &["alive"]).2, Some(1), "never ran");

    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status_path = cfg.join(riftpipe::boards::run::RUN_STATUS_FILE);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !status_path.is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let written = std::fs::metadata(&status_path).and_then(|m| m.modified());
    assert!(written.is_ok(), "boards run wrote no status");

    let (out, err, code) = boards(&cfg, &root, &["alive"]);
    assert_eq!((out.as_str(), err.as_str(), code), ("", "", Some(0)), "alive and silent");
    let (_, err, code) = boards(&cfg, &root, &["status"]);
    assert_eq!(code, Some(0));
    assert!(!err.contains("stale"), "stderr: {err}");
    let (_, err, code) = boards(&cfg, &root, &["run"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("already running"), "stderr: {err}");
    // Two 5 s ticks with nothing changed: no rewrite.
    std::thread::sleep(std::time::Duration::from_secs(11));
    assert_eq!(std::fs::metadata(&status_path).and_then(|m| m.modified()).ok(), written.ok(), "idle: not rewritten");

    let _ = child.kill();
    let _ = child.wait();
    let (out, err, code) = boards(&cfg, &root, &["alive"]);
    assert_eq!((out.as_str(), err.as_str(), code), ("", "", Some(1)), "killed: not alive, silent");
    let (_, err, _) = boards(&cfg, &root, &["status"]);
    assert!(err.contains("stale"), "a killed run's leftover status: {err}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `boards alive <dir|slug>`: exit 0 iff a process holds that board dir's peer lock.
#[test]
fn alive_follows_a_board_dirs_peer_lock() {
    let base = temp_dir("alive-peer");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let (_, err, code) = boards(&cfg, &root, &["host", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let dir = root.join("a");
    let dir_arg = dir.to_str().unwrap();
    assert_eq!(boards(&cfg, &root, &["alive", "a"]).2, Some(1));

    let lock = riftpipe::sync::control::lock_peer(&dir).expect("free lock");
    assert_eq!(boards(&cfg, &root, &["alive", "a"]).2, Some(0), "by slug");
    assert_eq!(boards(&cfg, &root, &["alive", dir_arg]).2, Some(0), "by dir");
    drop(lock);
    assert_eq!(boards(&cfg, &root, &["alive", dir_arg]).2, Some(1), "released");
    assert_eq!(boards(&cfg, &root, &["alive", "a", "b"]).2, Some(2), "usage");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn admin_verbs_accept_board_slug() {
    let base = temp_dir("admin-slug");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();

    let (_, err, code) = boards(&cfg, &root, &["host", "alpha"]);
    assert_eq!(code, Some(0), "stderr: {err}");

    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["requests", "alpha"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    let expected = format!("no auth state in {}", root.join("alpha").display());
    assert!(stderr.contains(&expected), "stderr: {stderr}");

    let _ = std::fs::remove_dir_all(&base);
}

/// Tests that point this process's key store at a temp config dir hold this.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RIFTPIPE_KEYSTORE=file and RIFTPIPE_CONFIG_DIR=`cfg` for in-process `secrets` calls; restored on drop.
struct KeystoreEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl KeystoreEnv {
    fn new(cfg: &Path) -> KeystoreEnv {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = ["RIFTPIPE_KEYSTORE", "RIFTPIPE_CONFIG_DIR"]
            .into_iter()
            .map(|k| (k, std::env::var_os(k)))
            .collect();
        std::env::set_var("RIFTPIPE_KEYSTORE", "file");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", cfg);
        KeystoreEnv { _guard: guard, prev }
    }
}

impl Drop for KeystoreEnv {
    fn drop(&mut self) {
        for (k, v) in &self.prev {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn device_id(cfg: &Path, dir: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .arg("device-id")
        .arg(dir)
        .env("RIFTPIPE_CONFIG_DIR", cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A board dir hosted by plain `riftpipe connect --accept` before this change (hal's
/// `/data/boards`: plaintext `.riftpipe-host` with an auth mark, `.device`, `<dir>.ticket`):
/// plain `connect` still reads it as is and leaves it plaintext; `boards host --dir` seals
/// it in place, and it is still the same board, device and link.
#[test]
fn a_plain_connect_dir_resumes_the_same_board_plain_then_sealed() {
    use riftpipe::sync::mesh::{host_resumes, load_or_create_host, read_auth_mark};
    let base = temp_dir("plain-upgrade");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    let dir = base.join("data-boards");
    std::fs::create_dir_all(&dir).unwrap();
    let _env = KeystoreEnv::new(&cfg);

    // Fixture: what a plain `connect --accept --access restricted` left behind.
    let sk = iroh::SecretKey::from_bytes(&[0x11; 32]);
    let secret = [0x22u8; 32];
    let host_fixture = format!("{}\n{}\n7\n", "11".repeat(32), "22".repeat(32));
    let device_seed = "33".repeat(32);
    let ticket = encode_ticket(&BoardSecret::Legacy(secret), &iroh::EndpointAddr::new(sk.public()), &[]);
    let sidecar = base.join("data-boards.ticket");
    std::fs::write(dir.join(".riftpipe-host"), &host_fixture).unwrap();
    std::fs::write(dir.join(".device"), &device_seed).unwrap();
    std::fs::write(&sidecar, &ticket).unwrap();
    let expected_device =
        riftpipe_core::security::identity::DeviceKey::from_seed(&[0x33; 32]).id().iter().map(|b| format!("{b:02x}")).collect::<String>();

    // After the upgrade, plain connect (no marker): same board, files untouched, no master key.
    assert!(host_resumes(&dir, false));
    let h1 = load_or_create_host(&dir, false).unwrap();
    assert_eq!((h1.sk, h1.board), (sk.to_bytes(), BoardSecret::Legacy(secret)));
    assert_eq!(read_auth_mark(&dir), 7);
    assert_eq!(device_id(&cfg, &dir), expected_device);
    assert_eq!(std::fs::read_to_string(dir.join(".riftpipe-host")).unwrap(), host_fixture);
    assert_eq!(std::fs::read_to_string(dir.join(".device")).unwrap(), device_seed);
    assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), ticket);
    assert!(!cfg.join("keys/master").exists(), "plain connect never touches the key store");

    // `boards host` takes the dir over: sealed in place, same board, device and link.
    let (_, err, code) = boards(&cfg, &root, &["host", "riftpipe", "--dir", dir.to_str().unwrap()]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(dir.join(".riftpipe-sealed").is_file());
    for path in [dir.join(".riftpipe-host"), dir.join(".device"), sidecar.clone()] {
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("rpsealed1:"), "{} not sealed", path.display());
        assert_no_plaintext_ticket(&text, &ticket);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    assert_eq!(riftpipe::security::secrets::read_secret_file(&dir.join(".riftpipe-host")).unwrap().unwrap(), host_fixture.as_bytes());
    assert!(host_resumes(&dir, false));
    let h2 = load_or_create_host(&dir, false).unwrap();
    assert_eq!((h2.sk, h2.board), (sk.to_bytes(), BoardSecret::Legacy(secret)), "same board after sealing");
    assert_eq!(h2.board.topic(), topic_from_secret(&secret));
    assert_eq!(read_auth_mark(&dir), 7, "the auth mark survives sealing");
    assert_eq!(device_id(&cfg, &dir), expected_device, "same device after sealing");
    let (out, err, code) = boards(&cfg, &root, &["link", "riftpipe"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(out.trim(), ticket, "same link after sealing");

    a_plaintext_join_link_still_works_and_gets_sealed(&cfg, &root);
    let _ = std::fs::remove_dir_all(&base);
}

/// A join link stored in plaintext by an older riftpipe still works with `boards link`,
/// and `seal_list_links` (what `boards run` does first) seals it in place, once. Called
/// from the test above: the process caches one device master key, so in-process sealing
/// stays on that test's config dir.
fn a_plaintext_join_link_still_works_and_gets_sealed(cfg: &Path, root: &Path) {
    use riftpipe::boards::list::{BoardEntry, BoardList, Role};

    let secret = [5u8; 32];
    let ticket = encode_ticket(&BoardSecret::Legacy(secret), &iroh::EndpointAddr::new(iroh::SecretKey::generate().public()), &[]);
    let list_path = cfg.join("boards.toml");
    let mut old = BoardList::load(&list_path).unwrap();
    let before = old.boards.len();
    old.add(BoardEntry {
        slug: "old".into(),
        dir: root.join("old"),
        role: Role::Join,
        access: None,
        restricted: true,
        request_name: Some("me".into()),
        link: Some(ticket.clone()),
        name: None,
        telemetry: false,
        telemetry_cap_bytes: None,
    })
    .unwrap();
    old.save(&list_path).unwrap();

    let (out, err, code) = boards(cfg, root, &["link", "old"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(out.trim(), ticket);

    let sealed = riftpipe::boards::list::seal_list_links(&list_path).unwrap();
    let text = std::fs::read_to_string(&list_path).unwrap();
    assert_no_plaintext_ticket(&text, &ticket);
    assert!(!cfg.join("boards.toml.sealed-tmp").exists());
    let entry = sealed.get("old").unwrap();
    assert!(entry.link.as_deref().unwrap().starts_with("rpsealed1:"));
    assert_eq!(BoardList::load(&list_path).unwrap(), sealed);
    let mut without_link = entry.clone();
    without_link.link = old.boards[before].link.clone();
    assert_eq!(without_link, old.boards[before], "only the link changed");

    let (out, err, code) = boards(cfg, root, &["link", "old"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(out.trim(), ticket);
    // The same link can't join twice, though the stored text is sealed.
    let (_, err, code) = boards(cfg, root, &["join", &ticket, "--as", "again"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("already on this device as “old”"), "stderr: {err}");

    riftpipe::boards::list::seal_list_links(&list_path).unwrap();
    assert_eq!(std::fs::read_to_string(&list_path).unwrap(), text, "a second run changes nothing");
}

/// `boards run` never mints over a sealed host file it can't open (the device master key
/// is gone): the board stays down, `retrying` with the error, the file untouched.
#[test]
fn run_refuses_a_sealed_host_file_that_wont_open() {
    let base = temp_dir("run-lost-key");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();

    let (_, err, code) = boards(&cfg, &root, &["host", "lost"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let host = root.join("lost/.riftpipe-host.v2");
    let before = std::fs::read(&host).unwrap();
    std::fs::remove_file(cfg.join("keys/master")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status_path = cfg.join(riftpipe::boards::run::RUN_STATUS_FILE);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut seen = None;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&status_path) {
            if let Ok(st) = serde_json::from_str::<riftpipe::boards::run::RunStatus>(&text) {
                if let Some(b) = st.boards.get("lost").filter(|b| b.state == "retrying") {
                    seen = b.error.clone();
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    let error = seen.expect("boards run should report the board as retrying");
    assert!(error.contains("won't open"), "error: {error}");
    assert_eq!(std::fs::read(&host).unwrap(), before, "never minted over");

    let _ = std::fs::remove_dir_all(&base);
}

/// `boards reset-auth-mark <slug>` drops the auth mark from a sealed host file (the restore
/// case: a trust log older than the mark), reports it, keeps the file sealed and the board
/// the same, and refuses while the board's peer is running (it holds `.riftpipe-peer.lock`).
#[test]
fn reset_auth_mark_drops_the_mark_from_a_sealed_host_file() {
    let base = temp_dir("reset-auth-mark");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    let dir = base.join("restored");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    // A host file with mark 7 on line 3, sealed in place by `boards host --dir`.
    let host_fixture = format!("{}\n{}\n7\n", "11".repeat(32), "22".repeat(32));
    std::fs::write(dir.join(".riftpipe-host"), &host_fixture).unwrap();
    let (_, err, code) = boards(&cfg, &root, &["host", "riftpipe", "--dir", dir.to_str().unwrap()]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let host = dir.join(".riftpipe-host");
    let sealed = std::fs::read_to_string(&host).unwrap();
    assert!(sealed.starts_with("rpsealed1:"));

    let (_, err, code) = boards(&cfg, &root, &["reset-auth-mark", "nope"]);
    assert_eq!(code, Some(1));
    assert!(err.contains("no board “nope”"), "stderr: {err}");

    // A running peer (it holds the peer lock), with an hour-old state file: refused, the file
    // untouched.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let state = dir.join(".riftpipe-auth.json");
    std::fs::write(&state, format!(r#"{{"pid":4242,"updatedAt":{}}}"#, now - 3600)).unwrap();
    let peer_lock = riftpipe::sync::control::lock_peer(&dir).expect("free lock");
    let (out, err, code) = boards(&cfg, &root, &["reset-auth-mark", "riftpipe"]);
    assert_eq!(code, Some(1), "stdout: {out}");
    assert!(err.contains("peer is running") && err.contains("pid 4242"), "stderr: {err}");
    assert_eq!(std::fs::read_to_string(&host).unwrap(), sealed, "untouched while running");

    // A dead peer's leftover (no lock holder, e.g. the restored backup's state file): the mark goes.
    drop(peer_lock);
    let (out, err, code) = boards(&cfg, &root, &["reset-auth-mark", "riftpipe"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("removed the auth mark (7 items)"), "stdout: {out}");
    assert!(out.contains(&host.display().to_string()), "stdout: {out}");
    let after = std::fs::read_to_string(&host).unwrap();
    assert!(after.starts_with("rpsealed1:"), "re-sealed");
    assert_ne!(after, sealed);
    assert!(!after.contains(&"11".repeat(32)) && !after.contains(&"22".repeat(32)), "no plaintext secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&host).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // Run again: it unseals and parses the host file, and finds no mark.
    let (out, err, code) = boards(&cfg, &root, &["reset-auth-mark", "riftpipe"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("no auth mark") && out.contains("nothing to remove"), "stdout: {out}");
    assert_eq!(std::fs::read_to_string(&host).unwrap(), after, "left untouched");

    let _ = std::fs::remove_dir_all(&base);
}

/// Everything `boards host`, `boards join` and a running `boards run` print (stdout and
/// stderr — what hal's pod log keeps) names a board by slug, fingerprint and host id, never
/// by its ticket: no 16-hex run of the board secret appears. Only `boards link` prints it.
#[test]
fn boards_output_never_shows_the_board_secret() {
    let base = temp_dir("no-secret-output");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let mut shown = String::new();

    let (out, err, code) = boards(&cfg, &root, &["host", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    shown += &out;
    shown += &err;
    std::fs::write(root.join("a/x.md"), "# from a\n").unwrap();

    let log = base.join("run.log");
    let file = std::fs::File::create(&log).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", &cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .stdout(std::process::Stdio::from(file.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(file))
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let wait = |what: &str, ok: &dyn Fn() -> bool| {
        while !ok() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting until {what}: {}", std::fs::read_to_string(&log).unwrap_or_default());
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    wait("the host wrote its ticket", &|| root.join("a.ticket").is_file());
    let (ticket, err, code) = boards(&cfg, &root, &["link", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let ticket = ticket.trim().to_string();

    let (out, err, code) = boards(&cfg, &root, &["join", &ticket, "--as", "b"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    shown += &out;
    shown += &err;
    wait("boards run joined b and synced x.md", &|| root.join("b/x.md").is_file());
    let _ = child.kill();
    let _ = child.wait();
    let run_log = std::fs::read_to_string(&log).unwrap();
    shown += &run_log;

    let decoded = riftpipe::sync::mesh::decode_ticket(&ticket).unwrap();
    let fp = riftpipe::sync::mesh::board_fingerprint(&decoded.board);
    assert_no_plaintext_ticket(&shown, &ticket);
    assert!(run_log.contains(&format!("(board {fp})")), "the host is named by fingerprint: {run_log}");
    assert!(run_log.contains(&format!("joining sealed board {fp}")), "the join is named by fingerprint: {run_log}");

    let _ = std::fs::remove_dir_all(&base);
}

/// `riftpipe boards <args>` with `input` on stdin.
fn boards_stdin(cfg: &Path, root: &Path, args: &[&str], input: &str) -> (String, String, Option<i32>) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .arg("boards")
        .args(args)
        .env("RIFTPIPE_CONFIG_DIR", cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code())
}

/// `boards join -` reads the link from stdin and `--link-file F` from a file, so it never
/// sits in argv (`ps`) or shell history; the argument form still works and says it leaks.
#[test]
fn boards_join_reads_the_link_from_stdin_or_a_file() {
    let base = temp_dir("join-stdin");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let link_of = |seed: u8| {
        let ticket = encode_ticket(&BoardSecret::Legacy([seed; 32]), &iroh::EndpointAddr::new(iroh::SecretKey::generate().public()), &[]);
        (format!("https://x/?b=from-url-{seed}#{ticket}"), ticket)
    };

    // stdin: its first non-blank line; the slug still comes from ?b=.
    let (url, ticket) = link_of(1);
    let (out, err, code) = boards_stdin(&cfg, &root, &["join", "-"], &format!("\n  {url}\nignored\n"));
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("joined board “from-url-1”"), "stdout: {out}");
    assert!(!err.contains("shows in ps"), "no argv warning for stdin: {err}");
    assert_no_plaintext_ticket(&format!("{out}{err}"), &ticket);
    let (out, _, code) = boards(&cfg, &root, &["link", "from-url-1"]);
    assert_eq!((code, out.trim()), (Some(0), ticket.as_str()), "the stored link is the stdin one");

    // --link-file, with --as and the board's other flags.
    let (url, ticket) = link_of(2);
    let file = base.join("link.txt");
    std::fs::write(&file, format!("  {url}\n\n")).unwrap();
    let (out, err, code) =
        boards(&cfg, &root, &["join", "--link-file", file.to_str().unwrap(), "--as", "filed", "--restricted"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("joined board “filed”"), "stdout: {out}");
    assert_no_plaintext_ticket(&format!("{out}{err}"), &ticket);
    let list = riftpipe::boards::list::BoardList::load(&cfg.join("boards.toml")).unwrap();
    assert!(list.get("filed").unwrap().restricted);

    // The argument form still joins, with a note that it leaks.
    let (url, _) = link_of(3);
    let (out, err, code) = boards(&cfg, &root, &["join", &url, "--as", "argv"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("joined board “argv”"), "stdout: {out}");
    assert!(err.contains("shows in ps and shell history"), "stderr: {err}");

    // Exactly one source; an empty stdin or a missing file is no link.
    let (url, _) = link_of(4);
    assert_eq!(boards_stdin(&cfg, &root, &["join", "-", "--link-file", file.to_str().unwrap()], &url).2, Some(2));
    assert_eq!(boards(&cfg, &root, &["join", &url, "--link-file", file.to_str().unwrap()]).2, Some(2));
    assert_eq!(boards(&cfg, &root, &["join"]).2, Some(2));
    assert_eq!(boards_stdin(&cfg, &root, &["join", "-", "-"], &url).2, Some(2));
    let (_, err, code) = boards_stdin(&cfg, &root, &["join", "-"], "");
    assert_eq!(code, Some(2));
    assert!(err.contains("not a board link"), "stderr: {err}");
    let (_, err, code) = boards(&cfg, &root, &["join", "--link-file", base.join("nope").to_str().unwrap()]);
    assert_eq!(code, Some(1));
    assert!(err.contains("reading the link from"), "stderr: {err}");
    assert_eq!(boards_stdin(&cfg, &root, &["link", "-"], "").2, Some(1), "`-` is a value only for join");

    let _ = std::fs::remove_dir_all(&base);
}

/// `riftpipe <args>` (any verb) against this test's config dir and boards root.
fn riftpipe_cmd(cfg: &Path, root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(args)
        .env("RIFTPIPE_CONFIG_DIR", cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", root)
        .output()
        .unwrap();
    (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code())
}

/// `boards run` in the background, its stdout+stderr in `log`.
fn spawn_boards_run(cfg: &Path, root: &Path, log: &Path) -> std::process::Child {
    let file = std::fs::File::create(log).unwrap();
    Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .args(["boards", "run"])
        .env("RIFTPIPE_CONFIG_DIR", cfg)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_BOARDS_DIR", root)
        .stdout(std::process::Stdio::from(file.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(file))
        .spawn()
        .unwrap()
}

/// Every `auth.state` under `<dir>/.riftpipe-sync/`.
fn auth_states(dir: &Path) -> Vec<PathBuf> {
    let Ok(boards) = std::fs::read_dir(dir.join(".riftpipe-sync")) else { return Vec::new() };
    boards.filter_map(|e| e.ok()).map(|e| e.path().join("auth.state")).filter(|p| p.is_file()).collect()
}

/// A board made with `boards host <slug> --access restricted|editor` starts under `boards run`
/// (tk_4112c200: it used to be refused for having no trust log): `boards host` founds it, so
/// the first run resumes it. A `--restricted` joiner's request is approved by safety code with
/// `riftpipe approve <slug> <code>` and then reads the board. The resume guard still holds: once
/// the trust log is deleted, `boards run` refuses the board.
#[test]
fn a_new_restricted_board_starts_under_boards_run_and_approves_a_joiner() {
    let base = temp_dir("restricted-host");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let x = root.join("x");

    let (_, err, code) = boards(&cfg, &root, &["host", "x", "--access", "restricted"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let (_, err, code) = boards(&cfg, &root, &["host", "e", "--access", "editor"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert_eq!(auth_states(&x).len(), 1, "boards host founded x's trust log");
    assert_eq!(auth_states(&root.join("e")).len(), 1, "and e's");
    assert!(x.join(".device").is_file());
    std::fs::write(x.join("secret.md"), "# for members only\n").unwrap();

    let log = base.join("run.log");
    let mut child = spawn_boards_run(&cfg, &root, &log);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    let wait = |what: &str, ok: &mut dyn FnMut() -> bool| {
        while !ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting until {what}: {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    let status_path = cfg.join(riftpipe::boards::run::RUN_STATUS_FILE);
    let state_of = |slug: &str| {
        let text = std::fs::read_to_string(&status_path).ok()?;
        let st = serde_json::from_str::<riftpipe::boards::run::RunStatus>(&text).ok()?;
        st.boards.get(slug).cloned()
    };
    wait("x and e host (tickets written, status running)", &mut || {
        root.join("x.ticket").is_file()
            && root.join("e.ticket").is_file()
            && state_of("x").is_some_and(|b| b.state == "running")
            && state_of("e").is_some_and(|b| b.state == "running")
    });

    let (ticket, err, code) = boards(&cfg, &root, &["link", "x"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let (_, err, code) =
        boards(&cfg, &root, &["join", ticket.trim(), "--as", "y", "--restricted", "--request-name", "Bob"]);
    assert_eq!(code, Some(0), "stderr: {err}");

    let mut request = None;
    wait("x's host lists y's join request", &mut || {
        let (out, _, code) = riftpipe_cmd(&cfg, &root, &["requests", "x", "--json"]);
        request = (code == Some(0))
            .then(|| serde_json::from_str::<serde_json::Value>(&out).ok())
            .flatten()
            .and_then(|v| v.as_array()?.first().cloned());
        request.is_some()
    });
    let request = request.unwrap();
    assert_eq!(request.get("name").and_then(|v| v.as_str()), Some("Bob"));
    assert_eq!(request.get("device").and_then(|v| v.as_str()), Some(device_id(&cfg, &root.join("y")).as_str()));
    assert!(!root.join("y/secret.md").exists(), "an unapproved joiner doesn't read the board");
    let code_text = request.get("safety").and_then(|v| v.as_str()).unwrap().replace(' ', "");
    let (out, err, code) = riftpipe_cmd(&cfg, &root, &["approve", "x", &code_text]);
    assert_eq!(code, Some(0), "stdout: {out} stderr: {err}");
    wait("the approved joiner reads x", &mut || root.join("y/secret.md").is_file());
    let _ = child.kill();
    let _ = child.wait();
    let run_log = std::fs::read_to_string(&log).unwrap();
    assert!(!run_log.contains("won't resume"), "no board was refused: {run_log}");

    // The guard: x's trust log deleted after a run → boards run refuses x.
    let states = auth_states(&x);
    assert_eq!(states.len(), 1);
    std::fs::remove_file(&states[0]).unwrap();
    let _ = std::fs::remove_file(&status_path);
    let mut child = spawn_boards_run(&cfg, &root, &log);
    let mut error = None;
    wait("boards run refuses x", &mut || {
        error = state_of("x").filter(|b| b.state == "retrying").and_then(|b| b.error);
        error.is_some()
    });
    let _ = child.kill();
    let _ = child.wait();
    let error = error.unwrap();
    assert!(error.contains("won't resume it") && error.contains("no persisted trust log"), "error: {error}");
    assert!(auth_states(&x).is_empty(), "nothing re-founded the deleted trust log");

    let _ = std::fs::remove_dir_all(&base);
}

/// SIGTERM (launchd's stop, `kickstart -k`, a pod rolling) ends `boards run` cleanly: each board's
/// session writes "stopped" to its `.riftpipe-sync.json` before the process exits, and
/// `boards-run.json` goes.
#[cfg(unix)]
#[test]
fn sigterm_leaves_each_boards_sync_file_stopped() {
    use riftpipe::sync::status::read_sync_status;
    let base = temp_dir("sigterm");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let (_, err, code) = boards(&cfg, &root, &["host", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let a = root.join("a");

    let log = base.join("run.log");
    let mut child = spawn_boards_run(&cfg, &root, &log);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !(riftpipe::sync::control::peer_running(&a) && read_sync_status(&a).is_some_and(|s| s.state != "stopped")) {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("a's session never started: {}", std::fs::read_to_string(&log).unwrap_or_default());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let killed = Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap();
    assert!(killed.success());
    let exit = child.wait().unwrap();
    let run_log = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(exit.success(), "{exit:?}: {run_log}");
    let s = read_sync_status(&a).expect("a's sync file");
    assert_eq!((s.state.as_str(), s.peers), ("stopped", 0), "{run_log}");
    assert!(!riftpipe::sync::control::peer_running(&a), "the lock went with the process");
    assert!(!cfg.join(riftpipe::boards::run::RUN_STATUS_FILE).exists(), "boards-run.json removed");
    let _ = std::fs::remove_dir_all(&base);
}

/// `boards status` adds each listed board's link from its `.riftpipe-sync.json`, and says "not
/// running" when no peer holds the board dir's lock.
#[test]
fn status_shows_each_boards_link() {
    use riftpipe::sync::status::{SyncStatus, SYNC_FILE};
    let base = temp_dir("status-link");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    for slug in ["a", "b", "c", "d"] {
        let (_, err, code) = boards(&cfg, &root, &["host", slug]);
        assert_eq!(code, Some(0), "stderr: {err}");
        std::fs::create_dir_all(root.join(slug)).unwrap();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let run = format!(
        r#"{{"pid":1,"ts":{now},"boards":{{"a":{{"state":"running","since":{now},"error":null}},"b":{{"state":"running","since":{now},"error":null}},"c":{{"state":"running","since":{now},"error":null}},"d":{{"state":"running","since":{now},"error":null}}}}}}"#
    );
    std::fs::write(cfg.join(riftpipe::boards::run::RUN_STATUS_FILE), run).unwrap();
    let a = SyncStatus {
        version: 1,
        pid: 1,
        state: "connected".into(),
        since: now,
        peers: 2,
        connected_since: Some(now - 30),
        last_peer_at: None,
        blocked: None,
        last_server_sync_ms: None,
    };
    let b = SyncStatus {
        state: "reconnecting".into(),
        peers: 0,
        connected_since: None,
        last_peer_at: Some(now - 300),
        blocked: Some("not-approved".into()),
        ..a.clone()
    };
    std::fs::write(root.join("a").join(SYNC_FILE), serde_json::to_vec(&a).unwrap()).unwrap();
    std::fs::write(root.join("b").join(SYNC_FILE), serde_json::to_vec(&b).unwrap()).unwrap();
    // d's peer was killed while connected: its file still says so, but nobody holds its lock.
    std::fs::write(root.join("d").join(SYNC_FILE), serde_json::to_vec(&a).unwrap()).unwrap();
    let _a_lock = riftpipe::sync::control::lock_peer(&root.join("a")).unwrap();
    let _b_lock = riftpipe::sync::control::lock_peer(&root.join("b")).unwrap();

    let (out, err, code) = boards(&cfg, &root, &["status"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let line = |slug: &str| out.lines().find(|l| l.starts_with(&format!("{slug} "))).unwrap_or_else(|| panic!("no {slug} line: {out}")).to_string();
    assert!(line("a").contains("— connected to 2 peers for 3"), "{out}");
    assert!(line("b").contains("— no peer connected, last synced 3"), "{out}");
    assert!(line("b").contains("; local edits held (not-approved)"), "{out}");
    assert!(!line("c").contains("—"), "no sync file, no link: {out}");
    assert!(line("d").contains("— not running, last synced 3"), "{out}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `boards status --json [<slug>]`: every listed board's topic, fingerprint, link and sync health
/// — with or without `boards run` — and `<slug>` keeps one board, in plain output too.
#[test]
fn status_json_reports_each_boards_topic_and_health() {
    use riftpipe::sync::status::{SyncStatus, SYNC_FILE};
    let base = temp_dir("status-json");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    for slug in ["a", "b"] {
        let (_, err, code) = boards(&cfg, &root, &["host", slug]);
        assert_eq!(code, Some(0), "stderr: {err}");
    }
    let (_, err, code) = boards(&cfg, &root, &["host", "c", "--name", "Client  C"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let topic = format!("0123abcd{}", "e".repeat(56));
    std::fs::create_dir_all(root.join("a/.riftpipe-sync").join(&topic)).unwrap();
    let a = SyncStatus {
        version: 1,
        pid: 1,
        state: "connected".into(),
        since: now,
        peers: 2,
        connected_since: Some(now - 30),
        last_peer_at: None,
        blocked: None,
        last_server_sync_ms: None,
    };
    std::fs::write(root.join("a").join(SYNC_FILE), serde_json::to_vec(&a).unwrap()).unwrap();
    let _a_lock = riftpipe::sync::control::lock_peer(&root.join("a")).unwrap();

    // No boards-run.json: plain status says so, --json still reports every board.
    let (_, err, code) = boards(&cfg, &root, &["status"]);
    assert_eq!((code, err.trim()), (Some(1), "riftpipe boards run isn't running here"));
    let (out, err, code) = boards(&cfg, &root, &["status", "--json"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["boards", "now", "run", "version"]);
    assert_eq!(v["version"], 1);
    assert_eq!(v["run"], serde_json::json!({ "alive": false, "pid": null, "ts": null }));
    let boards_json = v["boards"].as_array().unwrap();
    let slugs: Vec<&str> = boards_json.iter().map(|b| b["slug"].as_str().unwrap()).collect();
    assert_eq!(slugs, ["a", "b", "c"]);

    let ba = &boards_json[0];
    let mut keys: Vec<&str> = ba.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["dir", "fingerprint", "health", "name", "peerRunning", "role", "run", "slug", "sync", "topic"]
    );
    assert_eq!(ba["dir"], root.join("a").to_str().unwrap());
    assert_eq!(ba["role"], "host");
    assert_eq!(ba["topic"], topic.as_str());
    assert_eq!(ba["fingerprint"], "0123abcd");
    assert_eq!(ba["peerRunning"], true);
    assert_eq!(ba["sync"]["connectedSince"], now - 30);
    assert_eq!(ba["run"], serde_json::Value::Null);
    assert_eq!(ba["health"]["state"], "synced");
    assert_eq!(ba["health"]["ok"], true);
    assert_eq!(ba["health"]["peers"], 2);
    assert_eq!(ba["health"]["why"], serde_json::Value::Null);

    let bb = &boards_json[1];
    assert_eq!((bb["topic"].is_null(), bb["fingerprint"].is_null(), bb["sync"].is_null()), (true, true, true));
    assert_eq!((&bb["peerRunning"], &bb["health"]["state"], &bb["health"]["ok"]), (&serde_json::json!(false), &serde_json::json!("stopped"), &serde_json::json!(false)));
    assert!(bb["health"]["why"].as_str().unwrap().starts_with("riftpipe boards run isn't running here"), "{bb}");
    assert_eq!(boards_json[2]["name"], "Client C", "the synced name");

    // A run that retries b: its entry and why; `<slug>` keeps b only.
    let run = format!(
        r#"{{"pid":7,"ts":{now},"boards":{{"a":{{"state":"running","since":{now},"error":null}},"b":{{"state":"retrying","since":{now},"error":"dial failed"}}}}}}"#
    );
    std::fs::write(cfg.join(riftpipe::boards::run::RUN_STATUS_FILE), run).unwrap();
    let (out, err, code) = boards(&cfg, &root, &["status", "--json", "b"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((&v["run"]["alive"], &v["run"]["pid"]), (&serde_json::json!(false), &serde_json::json!(7)));
    let only = v["boards"].as_array().unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0]["run"]["state"], "retrying");
    assert_eq!(only[0]["run"]["error"], "dial failed");

    let (out, err, code) = boards(&cfg, &root, &["status", "a"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.lines().any(|l| l.starts_with("a ") && l.contains("— connected to 2 peers")), "{out}");
    assert!(!out.lines().any(|l| l.starts_with("b ")), "{out}");

    let (_, err, code) = boards(&cfg, &root, &["status", "--json", "nope"]);
    assert_eq!((code, err.trim()), (Some(1), "no board “nope” on this device"));
    let (_, _, code) = boards(&cfg, &root, &["status", "a", "b"]);
    assert_eq!(code, Some(2));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn legacy_v1_host_file_and_link_unchanged() {
    use riftpipe::sync::mesh::{
        decode_ticket, drop_auth_mark, load_or_create_device, load_or_create_host, raise_auth_mark,
        read_host, set_delegated, HOST_FILE, HOST_FILE_V2,
    };
    use riftpipe::sync::tree::TreePeer;
    use riftpipe_core::security::crypto::BoardSecret;
    use riftpipe_core::security::identity::{BoardBinding, DeviceKey};

    let base = temp_dir("legacy-v1");
    let dv1 = base.join("v1");
    let dv2 = base.join("v2");
    std::fs::create_dir_all(&dv1).unwrap();
    std::fs::create_dir_all(&dv2).unwrap();

    let sk = iroh::SecretKey::generate();
    let secret = [0x42u8; 32];
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    std::fs::write(dv1.join(HOST_FILE), format!("{}\n{}\n", hex(&sk.to_bytes()), hex(&secret))).unwrap();

    let h = load_or_create_host(&dv1, false).unwrap();
    assert_eq!(h.version, 1);
    assert_eq!(h.board, BoardSecret::Legacy(secret));
    assert!(!dv1.join(HOST_FILE_V2).exists(), "legacy dir stays on v1 host file");

    let addr = iroh::EndpointAddr::new(h.secret_key().public());
    let link = encode_ticket(&h.board, &addr, &[]);
    assert!(!link.starts_with("t2."), "legacy v1 emits bare hex ticket: {link}");
    let decoded = decode_ticket(&link).expect("v1 link decodes");
    assert_eq!(decoded.board, BoardSecret::Legacy(secret));

    let binding = BoardBinding::from_secret(&h.board);
    assert_eq!(binding.creator, None);
    let k1 = DeviceKey::from_seed(&[1u8; 32]);
    let k2 = DeviceKey::from_seed(&[2u8; 32]);

    let mut reject_bound = TreePeer::new();
    reject_bound.set_board(binding);
    reject_bound.set_identity(DeviceKey::from_seed(&[2u8; 32]), true);
    assert!(!reject_bound.add_trust(k2.bound_genesis(&binding.topic, None)));
    assert_eq!(reject_bound.founder(), None, "legacy board rejects BoundGenesis");

    let mut accept_genesis = TreePeer::new();
    accept_genesis.set_board(binding);
    accept_genesis.set_identity(DeviceKey::from_seed(&[1u8; 32]), true);
    assert!(accept_genesis.add_trust(k1.genesis()));
    assert_eq!(accept_genesis.founder(), Some(k1.id()), "legacy board accepts Genesis");

    let h2 = load_or_create_host(&dv2, false).unwrap();
    assert_eq!(h2.version, 2);
    let creator_key = load_or_create_device(&dv2).unwrap();
    let del = creator_key.delegate_claim(&h2.board.topic(), k2.id(), [9u8; 16]);
    set_delegated(&dv2, Some(del.clone())).unwrap();
    raise_auth_mark(&dv2, 42).unwrap();
    let after_raise = read_host(&dv2).unwrap().unwrap();
    assert_eq!(after_raise.auth_mark, 42);
    assert_eq!(after_raise.delegated.as_ref(), Some(&del), "raise_auth_mark preserves delegated");
    assert_eq!(drop_auth_mark(&dv2).unwrap(), 42);
    let after_drop = read_host(&dv2).unwrap().unwrap();
    assert_eq!(after_drop.auth_mark, 0);
    assert_eq!(after_drop.delegated.as_ref(), Some(&del), "drop_auth_mark preserves delegated");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn malformed_t2_and_inv1_reject_without_signaling() {
    let base = temp_dir("malformed-ticket");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let sig_url = format!("ws://{}", listener.local_addr().unwrap());

    for (idx, bad) in ["t2.bad", "inv1.bad"].iter().enumerate() {
        let d = base.join(format!("peer-{idx}"));
        std::fs::create_dir_all(&d).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
            .args(["connect", bad, d.to_str().unwrap(), "--signal", &sig_url])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{bad} must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("invalid or unsupported board ticket"), "{bad} stderr: {stderr}");
        let err = listener.accept().expect_err("must never dial --signal on malformed prefixed ticket");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn boards_telemetry_configure_enable_status_disable_unconfigure() {
    use riftpipe::sync::mesh::{encode_ticket, load_or_create_device, load_or_create_host};
    use riftpipe::sync::tree::TreePeer;
    use riftpipe_core::security::crypto::BoardSecret;
    use riftpipe_core::security::identity::BoardBinding;

    let base = temp_dir("telemetry-cli");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    let board_dir = root.join("alpha");
    std::fs::create_dir_all(&board_dir).unwrap();

    // Create an unsealed host + device so in-process seeding and CLI subprocesses share the dir.
    let host = load_or_create_host(&board_dir, false).unwrap();
    let dev = load_or_create_device(&board_dir).unwrap();
    let mut list = riftpipe::boards::list::BoardList::default();
    list.boards.push(riftpipe::boards::list::BoardEntry {
        slug: "alpha".to_string(),
        dir: board_dir.clone(),
        role: riftpipe::boards::list::Role::Host,
        name: None,
        link: None,
        restricted: true,
        access: None,
        request_name: None,
        telemetry: false,
        telemetry_cap_bytes: None,
    });
    list.save(&cfg.join("boards.toml")).unwrap();
    let mut peer = TreePeer::new();
    peer.lock_mesh_tree(&board_dir).unwrap();
    peer.set_board(BoardBinding::from_secret(&host.board));
    peer.set_identity(dev, true);
    let genesis = peer.make_genesis(None).unwrap();
    let _ = peer.add_trust(genesis);
    peer.save_auth(&board_dir);

    // 1. Status before configure: absent, telemetry=false.
    let (out, err, code) = boards(&cfg, &root, &["telemetry", "status", "--json", "alpha"]);
    assert_eq!(code, Some(0), "status stderr: {err}");
    let b: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(b["slug"], "alpha");
    assert_eq!(b["telemetry"], false);
    assert_eq!(b["manifest"], "absent");
    assert_eq!(b["ticketPresent"], false);

    // 2. Configure with a valid t2. collector ticket.
    let collector_ticket = encode_ticket(
        &BoardSecret::generate_bound(host.board.creator().unwrap_or([1u8; 32])),
        &iroh::EndpointAddr::new(iroh::SecretKey::generate().public()),
        &[],
    );
    let (_, err, code) = boards(
        &cfg,
        &root,
        &[
            "telemetry",
            "configure",
            "alpha",
            "--invite",
            &collector_ticket,
            "--label",
            "homelab",
            "--interval-ms",
            "20000",
        ],
    );
    assert_eq!(code, Some(0), "configure stderr: {err}");

    let (out, err, code) = boards(&cfg, &root, &["telemetry", "status", "--json", "alpha"]);
    assert_eq!(code, Some(0), "status after configure stderr: {err}");
    let b: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(b["manifest"], "active");
    assert_eq!(b["collectorLabel"], "homelab");
    assert_eq!(b["intervalMs"], 20_000);
    assert_eq!(b["telemetry"], false);

    // 3. Enable telemetry with custom cap-bytes (t2. ticket requires no network).
    let (_, err, code) = boards(
        &cfg,
        &root,
        &["telemetry", "enable", "alpha", "--cap-bytes", "67108864"],
    );
    assert_eq!(code, Some(0), "enable stderr: {err}");

    let (out, err, code) = boards(&cfg, &root, &["telemetry", "status", "--json", "alpha"]);
    assert_eq!(code, Some(0), "status after enable stderr: {err}");
    let b: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(b["telemetry"], true);
    assert_eq!(b["capBytes"], 67_108_864);
    assert_eq!(b["ticketPresent"], true);

    // 4. Disable telemetry.
    let (_, err, code) = boards(&cfg, &root, &["telemetry", "disable", "alpha"]);
    assert_eq!(code, Some(0), "disable stderr: {err}");

    let (out, err, code) = boards(&cfg, &root, &["telemetry", "status", "--json", "alpha"]);
    assert_eq!(code, Some(0), "status after disable stderr: {err}");
    let b: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(b["telemetry"], false);
    assert_eq!(b["ticketPresent"], true);

    // 5. Unconfigure manifest.
    let (_, err, code) = boards(&cfg, &root, &["telemetry", "unconfigure", "alpha"]);
    assert_eq!(code, Some(0), "unconfigure stderr: {err}");

    let (out, err, code) = boards(&cfg, &root, &["telemetry", "status", "--json", "alpha"]);
    assert_eq!(code, Some(0), "status after unconfigure stderr: {err}");
    let b: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(b["manifest"], "unconfigured");

    let _ = std::fs::remove_dir_all(&base);
}
