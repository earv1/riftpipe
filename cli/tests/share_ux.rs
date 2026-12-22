//! Hermetic end-to-end CLI tests for the Share 5/7 UX (`riftpipe share`,
//! `riftpipe join`, `riftpipe shares`, `riftpipe invite add|list|revoke`,
//! and `riftpipe peers list|revoke`).
//!
//! All tests run strictly against `env!("CARGO_BIN_EXE_riftpipe")` with an
//! in-process loopback `iroh_relay::server::Server`, `LocalPkarrRelay`, an
//! isolated `RIFTPIPE_CONFIG_DIR`, `RIFTPIPE_KEYSTORE=file`, and
//! `RIFTPIPE_PORTMAPPER=off` — zero external network/LAN probes and zero OS
//! keychain interaction.

use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;

const BUDGET: Duration = Duration::from_secs(60);
const CMD_TIMEOUT: Duration = Duration::from_secs(60);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_riftpipe")
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hermetic loopback environment for CLI E2E tests.
struct HermeticEnv {
    relay_server: Option<Server>,
    relay_url: String,
    _pkarr: LocalPkarrRelay,
    pkarr_url: String,
    root: PathBuf,
    config_dir: PathBuf,
}

impl HermeticEnv {
    async fn new(label: &str) -> Self {
        let mut relay_cfg = ServerConfig::default();
        relay_cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let relay_server = Server::spawn(relay_cfg)
            .await
            .expect("spawn local iroh relay");
        let relay_url = format!(
            "http://{}",
            relay_server.http_addr().expect("relay http addr")
        );

        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
        let pkarr_url = pkarr.url().to_string();

        let root = std::env::temp_dir().join(format!(
            "riftpipe-share-ux-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config_dir");

        Self {
            relay_server: Some(relay_server),
            relay_url,
            _pkarr: pkarr,
            pkarr_url,
            root,
            config_dir,
        }
    }

    fn subdir(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir_all(&p).expect("create subdir");
        p
    }

    fn net_args(&self) -> [&str; 4] {
        [
            "--relay",
            &self.relay_url,
            "--pkarr-relay",
            &self.pkarr_url,
        ]
    }

    fn base_cmd(&self) -> Command {
        let mut cmd = Command::new(bin());
        cmd.env("RIFTPIPE_CONFIG_DIR", &self.config_dir)
            .env("RIFTPIPE_KEYSTORE", "file")
            .env("RIFTPIPE_PORTMAPPER", "off")
            .env_remove("RIFTPIPE_IROH_RELAY")
            .env_remove("RIFTPIPE_IROH_PKARR");
        cmd
    }

    fn spawn_bg(&self, args: &[&str], cwd: Option<&Path>) -> ChildGuard {
        let mut cmd = self.base_cmd();
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn riftpipe {args:?}: {e}"));
        ChildGuard::new(child, format!("riftpipe {}", args.join(" ")))
    }

    async fn run(&self, args: &[&str], cwd: Option<&Path>) -> Output {
        self.spawn_bg(args, cwd).wait_output(CMD_TIMEOUT).await
    }

    async fn shutdown(mut self) {
        if let Some(server) = self.relay_server.take() {
            let _ = server.shutdown().await;
        }
    }
}

impl Drop for HermeticEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Kill-on-drop wrapper around a spawned child process that drains stdout/stderr
/// on background threads so pipes never block.
struct ChildGuard {
    child: Option<Child>,
    desc: String,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
}

impl ChildGuard {
    fn new(mut child: Child, desc: String) -> Self {
        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));

        let stdout_thread = child.stdout.take().map(|mut reader| {
            let buf = Arc::clone(&stdout_buf);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&chunk[..n]);
                    buf.lock().unwrap().push_str(&text);
                }
            })
        });

        let stderr_thread = child.stderr.take().map(|mut reader| {
            let buf = Arc::clone(&stderr_buf);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&chunk[..n]);
                    buf.lock().unwrap().push_str(&text);
                }
            })
        });

        Self {
            child: Some(child),
            desc,
            stdout_buf,
            stderr_buf,
            stdout_thread,
            stderr_thread,
        }
    }

    fn stdout_snapshot(&self) -> String {
        self.stdout_buf.lock().unwrap().clone()
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_buf.lock().unwrap().clone()
    }

    fn try_exit_status(&mut self) -> Option<ExitStatus> {
        self.child.as_mut().and_then(|c| c.try_wait().ok().flatten())
    }

    /// Wait until stdout contains a complete top-level JSON object (skipping any
    /// interleaved `SYNCED:` / `DELETED:` breadcrumb lines emitted by `TreePeer`).
    async fn wait_stdout_json(&mut self, timeout: Duration) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        loop {
            let out = self.stdout_snapshot();
            for (idx, _) in out.match_indices('{') {
                if idx > 0 && !out.as_bytes()[idx - 1].is_ascii_whitespace() {
                    continue;
                }
                if let Some(Ok(val)) = serde_json::Deserializer::from_str(&out[idx..])
                    .into_iter::<serde_json::Value>()
                    .next()
                {
                    if val.is_object() {
                        return val;
                    }
                }
            }
            if let Some(status) = self.try_exit_status() {
                panic!(
                    "child exited early ({status}) before printing valid JSON ({}):\nstdout:\n{out}\nstderr:\n{}",
                    self.desc,
                    self.stderr_snapshot()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for JSON stdout ({}):\nstdout:\n{out}\nstderr:\n{}",
                self.desc,
                self.stderr_snapshot()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait until stdout satisfies `pred`.
    async fn wait_stdout_until(
        &mut self,
        timeout: Duration,
        what: &str,
        pred: impl Fn(&str) -> bool,
    ) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let out = self.stdout_snapshot();
            if pred(&out) {
                return out;
            }
            if let Some(status) = self.try_exit_status() {
                panic!(
                    "child exited early ({status}) while waiting for {what} ({}):\nstdout:\n{out}\nstderr:\n{}",
                    self.desc,
                    self.stderr_snapshot()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what} ({}):\nstdout:\n{out}\nstderr:\n{}",
                self.desc,
                self.stderr_snapshot()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait for the child to exit cleanly within `timeout`.
    async fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(ref mut c) = self.child {
                if let Some(status) = c.try_wait().expect("try_wait") {
                    self.child = None;
                    return status;
                }
            } else {
                panic!("wait_exit called after child already exited ({})", self.desc);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for child exit ({}):\nstdout:\n{}\nstderr:\n{}",
                self.desc,
                self.stdout_snapshot(),
                self.stderr_snapshot()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    /// Wait for the child to exit cleanly within `timeout`, join pipe drainers,
    /// and return its full [`Output`]. On timeout, `Drop` kills and reaps the child.
    async fn wait_output(mut self, timeout: Duration) -> Output {
        let status = self.wait_exit(timeout).await;
        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.stderr_thread.take() {
            let _ = t.join();
        }
        Output {
            status,
            stdout: self.stdout_snapshot().into_bytes(),
            stderr: self.stderr_snapshot().into_bytes(),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn assert_ok(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_no_riftpipe_dotfiles(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        assert!(
            !name_str.starts_with(".riftpipe"),
            "unexpected .riftpipe* artifact {} in {}",
            name_str,
            dir.display()
        );
    }
}

async fn wait_file_content(path: &Path, expected: &str, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = std::fs::read_to_string(path) {
            if content == expected {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what} at {} (current: {:?})",
            path.display(),
            std::fs::read_to_string(path).ok()
        );
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
}

// ── Test 1 ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_single_file_share_and_join_once() {
    let env = HermeticEnv::new("single-file").await;
    let host_dir = env.subdir("host");
    let join_dir = env.subdir("join");
    let host_state = env.subdir("host-state");
    let join_state = env.subdir("join-state");

    let host_file = host_dir.join("report.txt");
    let sibling_file = host_dir.join("other.txt");
    std::fs::write(&host_file, "hello single file\n").unwrap();
    std::fs::write(&sibling_file, "sibling should not sync\n").unwrap();

    let net = env.net_args();
    let host_file_s = host_file.to_string_lossy().into_owned();
    let host_state_s = host_state.to_string_lossy().into_owned();
    let mut host = env.spawn_bg(
        &[
            "share",
            &host_file_s,
            "--auto-approve",
            "--format",
            "json",
            "--state-dir",
            &host_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    let json = host.wait_stdout_json(BUDGET).await;
    let invite = json["invite"].as_str().expect("invite string");
    assert!(invite.starts_with("inv1."), "expected inv1., got {invite}");
    assert_eq!(json["mode"], "rw");
    assert_eq!(json["targetKind"], "file");

    let join_file = join_dir.join("report.txt");
    let join_file_s = join_file.to_string_lossy().into_owned();
    let join_state_s = join_state.to_string_lossy().into_owned();
    let join_out = env
        .run(
            &[
                "join",
                invite,
                &join_file_s,
                "--once",
                "--state-dir",
                &join_state_s,
                net[0],
                net[1],
                net[2],
                net[3],
            ],
            None,
        )
        .await;
    assert_ok(&join_out, "riftpipe join --once");

    assert_eq!(
        std::fs::read_to_string(&join_file).expect("read joined report.txt"),
        "hello single file\n"
    );
    assert!(
        !join_dir.join("other.txt").exists(),
        "unrelated sibling file must not be synced"
    );
    assert_no_riftpipe_dotfiles(&host_dir);
    assert_no_riftpipe_dotfiles(&join_dir);

    let stop_out = env
        .run(&["shares", "stop", "--state-dir", &host_state_s], None)
        .await;
    assert_ok(&stop_out, "riftpipe shares stop");

    let status = host.wait_exit(Duration::from_secs(15)).await;
    assert_eq!(status.code(), Some(0), "host must exit 0 on shares stop");

    env.shutdown().await;
}

// ── Test 2 ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_folder_continuous_sync_and_shares_lifecycle() {
    let env = HermeticEnv::new("folder-lifecycle").await;
    let host_dir = env.subdir("host");
    let join_dir = env.subdir("join");
    let host_state = env.subdir("host-state");
    let join_state = env.subdir("join-state");

    std::fs::write(host_dir.join("a.md"), "# initial doc\n").unwrap();

    let net = env.net_args();
    let host_dir_s = host_dir.to_string_lossy().into_owned();
    let host_state_s = host_state.to_string_lossy().into_owned();
    let mut host = env.spawn_bg(
        &[
            "share",
            &host_dir_s,
            "--name",
            "notes",
            "--auto-approve",
            "--uses",
            "2",
            "--format",
            "json",
            "--state-dir",
            &host_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    let json = host.wait_stdout_json(BUDGET).await;
    let invite = json["invite"].as_str().expect("invite string").to_string();

    let join_dir_s = join_dir.to_string_lossy().into_owned();
    let join_state_s = join_state.to_string_lossy().into_owned();
    let mut joiner = env.spawn_bg(
        &[
            "join",
            &invite,
            &join_dir_s,
            "--name",
            "laptop",
            "--state-dir",
            &join_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    wait_file_content(
        &join_dir.join("a.md"),
        "# initial doc\n",
        BUDGET,
        "joiner initial a.md",
    )
    .await;

    // Bidirectional sync: joiner writes b.md -> host receives b.md.
    std::fs::write(join_dir.join("b.md"), "# from laptop\n").unwrap();
    wait_file_content(
        &host_dir.join("b.md"),
        "# from laptop\n",
        BUDGET,
        "host bidirectional b.md",
    )
    .await;

    // `riftpipe shares list --json` shows both host ("notes") and joiner ("laptop") running.
    let list_out = env.run(&["shares", "list", "--json"], None).await;
    assert_ok(&list_out, "riftpipe shares list --json");
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("parse shares list json");
    let entries = list_json.as_array().expect("shares list array");

    let notes_entry = entries
        .iter()
        .find(|e| e["name"] == "notes")
        .unwrap_or_else(|| panic!("missing notes in shares list: {list_json}"));
    assert_eq!(notes_entry["role"], "host");
    assert_eq!(notes_entry["running"], true);

    let laptop_entry = entries
        .iter()
        .find(|e| e["name"] == "laptop")
        .unwrap_or_else(|| panic!("missing laptop in shares list: {list_json}"));
    assert_eq!(laptop_entry["role"], "joiner");
    assert_eq!(laptop_entry["running"], true);

    // `riftpipe shares status notes --json` reports running, peers_connected >= 1, epoch >= 1.
    let deadline = Instant::now() + Duration::from_secs(15);
    let status_json = loop {
        let out = env.run(&["shares", "status", "notes", "--json"], None).await;
        assert_ok(&out, "riftpipe shares status notes --json");
        let v: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse shares status json");
        let peers_connected = v["peers_connected"].as_u64().unwrap_or(0);
        let epoch = v["epoch"].as_u64().unwrap_or(0);
        if v["running"] == true && peers_connected >= 1 && epoch >= 1 {
            break v;
        }
        assert!(
            Instant::now() < deadline,
            "shares status never showed running with peers_connected >= 1 & epoch >= 1: {v}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status_json["running"], true);
    assert!(status_json["peers_connected"].as_u64().unwrap_or(0) >= 1);
    assert!(status_json["epoch"].as_u64().unwrap_or(0) >= 1);

    // Stop both cleanly by share name.
    let stop_laptop = env.run(&["shares", "stop", "laptop"], None).await;
    assert_ok(&stop_laptop, "riftpipe shares stop laptop");
    assert_eq!(
        joiner.wait_exit(Duration::from_secs(15)).await.code(),
        Some(0),
        "joiner must exit 0 on shares stop"
    );

    let stop_notes = env.run(&["shares", "stop", "notes"], None).await;
    assert_ok(&stop_notes, "riftpipe shares stop notes");
    assert_eq!(
        host.wait_exit(Duration::from_secs(15)).await.code(),
        Some(0),
        "host must exit 0 on shares stop"
    );

    let after_status = env.run(&["shares", "status", "notes", "--json"], None).await;
    assert_ok(&after_status, "riftpipe shares status notes --json after stop");
    let after_json: serde_json::Value =
        serde_json::from_slice(&after_status.stdout).expect("parse post-stop status json");
    assert_eq!(after_json["running"], false);

    env.shutdown().await;
}

// ── Test 3 ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_output_formats_and_directional_modes() {
    let env = HermeticEnv::new("formats-and-modes").await;
    let dir = env.subdir("content");
    let single_file = dir.join("hello.txt");
    std::fs::write(&single_file, "hi\n").unwrap();

    let net = env.net_args();
    let dir_s = dir.to_string_lossy().into_owned();
    let file_s = single_file.to_string_lossy().into_owned();

    // --mode ro starts cleanly as a read-only viewer share.
    let ro_state = env.subdir("state-ro").to_string_lossy().into_owned();
    let mut ro_host = env.spawn_bg(
        &[
            "share",
            &dir_s,
            "--mode",
            "ro",
            "--state-dir",
            &ro_state,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );
    let ro_stdout = ro_host
        .wait_stdout_until(BUDGET, "ro share output", |s| {
            s.contains("Mode:     ro (viewer)") && s.contains("riftpipe join 'inv1.")
        })
        .await;
    assert!(
        ro_stdout.contains("Mode:     ro (viewer)"),
        "expected ro (viewer) mode line: {ro_stdout}"
    );
    let stop_ro = env
        .run(&["shares", "stop", "--state-dir", &ro_state], None)
        .await;
    assert_ok(&stop_ro, "stop --mode ro host");
    assert_eq!(
        ro_host.wait_exit(Duration::from_secs(15)).await.code(),
        Some(0)
    );

    // --mode drop starts cleanly on a directory as a blind drop-box share.
    let drop_dir = env.subdir("drop-inbox");
    let drop_dir_s = drop_dir.to_string_lossy().into_owned();
    let drop_state = env.subdir("state-drop").to_string_lossy().into_owned();
    let mut drop_host = env.spawn_bg(
        &[
            "share",
            &drop_dir_s,
            "--mode",
            "drop",
            "--state-dir",
            &drop_state,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );
    let drop_stdout = drop_host
        .wait_stdout_until(BUDGET, "drop share output", |s| {
            s.contains("Mode:     drop (blind drop-box)") && s.contains("riftpipe join 'inv1.")
        })
        .await;
    assert!(
        drop_stdout.contains("Mode:     drop (blind drop-box)"),
        "expected drop (blind drop-box) mode line: {drop_stdout}"
    );
    let stop_drop = env
        .run(&["shares", "stop", "--state-dir", &drop_state], None)
        .await;
    assert_ok(&stop_drop, "stop --mode drop host");
    assert_eq!(
        drop_host.wait_exit(Duration::from_secs(15)).await.code(),
        Some(0)
    );

    // --mode drop on a single file must fail closed.
    let drop_file_state = env.subdir("state-drop-file").to_string_lossy().into_owned();
    let drop_file_out = env
        .run(
            &[
                "share",
                &file_s,
                "--mode",
                "drop",
                "--state-dir",
                &drop_file_state,
                net[0],
                net[1],
                net[2],
                net[3],
            ],
            None,
        )
        .await;
    assert!(
        !drop_file_out.status.success(),
        "--mode drop on a single file must fail closed"
    );
    let drop_file_err = String::from_utf8_lossy(&drop_file_out.stderr);
    assert!(
        drop_file_err.contains("directory"),
        "expected directory requirement message for --mode drop on a file, got: {drop_file_err}"
    );
    // --format md emits clean markdown with heading, ```sh fence, and riftpipe join 'inv1...'.
    let md_state = env.subdir("state-md").to_string_lossy().into_owned();
    let mut md_host = env.spawn_bg(
        &[
            "share",
            &dir_s,
            "--format",
            "md",
            "--auto-approve",
            "--state-dir",
            &md_state,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );
    let md_stdout = md_host
        .wait_stdout_until(BUDGET, "markdown share output", |s| {
            s.contains("## ") && s.contains("```sh") && s.contains("riftpipe join 'inv1.")
        })
        .await;
    assert!(md_stdout.contains("## "), "markdown missing heading: {md_stdout}");
    assert!(md_stdout.contains("```sh"), "markdown missing sh fence: {md_stdout}");
    assert!(
        md_stdout.contains("riftpipe join 'inv1."),
        "markdown missing join command: {md_stdout}"
    );
    let stop_md = env
        .run(&["shares", "stop", "--state-dir", &md_state], None)
        .await;
    assert_ok(&stop_md, "stop --format md host");
    assert_eq!(md_host.wait_exit(Duration::from_secs(15)).await.code(), Some(0));

    // --format json emits clean parseable JSON with required fields.
    let json_state = env.subdir("state-json").to_string_lossy().into_owned();
    let mut json_host = env.spawn_bg(
        &[
            "share",
            &dir_s,
            "--format",
            "json",
            "--auto-approve",
            "--state-dir",
            &json_state,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );
    let v = json_host.wait_stdout_json(BUDGET).await;
    assert!(
        v["shareId"].as_str().is_some_and(|s| !s.is_empty()),
        "missing shareId: {v}"
    );
    assert!(
        v["invite"].as_str().is_some_and(|s| s.starts_with("inv1.")),
        "missing inv1. invite: {v}"
    );
    assert!(
        v["expiresAtMs"].as_u64().is_some_and(|n| n > 0),
        "missing expiresAtMs: {v}"
    );
    assert_eq!(v["mode"], "rw");
    assert!(
        v["joinCommand"]
            .as_str()
            .is_some_and(|s| s.starts_with("riftpipe join 'inv1.")),
        "missing joinCommand: {v}"
    );

    let stop_json = env
        .run(&["shares", "stop", "--state-dir", &json_state], None)
        .await;
    assert_ok(&stop_json, "stop --format json host");
    assert_eq!(
        json_host.wait_exit(Duration::from_secs(15)).await.code(),
        Some(0)
    );

    env.shutdown().await;
}

// ── Test 4 ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_single_use_invite_rejection_and_invite_add() {
    let env = HermeticEnv::new("single-use-invite").await;
    let host_dir = env.subdir("host");
    let j1_dir = env.subdir("j1");
    let j2_dir = env.subdir("j2");
    let host_state = env.subdir("host-state");
    let j1_state = env.subdir("j1-state");
    let j2_state = env.subdir("j2-state");

    std::fs::write(host_dir.join("doc.txt"), "single-use payload\n").unwrap();

    let net = env.net_args();
    let host_dir_s = host_dir.to_string_lossy().into_owned();
    let host_state_s = host_state.to_string_lossy().into_owned();
    let mut host = env.spawn_bg(
        &[
            "share",
            &host_dir_s,
            "--name",
            "docs",
            "--uses",
            "1",
            "--auto-approve",
            "--format",
            "json",
            "--state-dir",
            &host_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    let host_json = host.wait_stdout_json(BUDGET).await;
    let invite1 = host_json["invite"].as_str().expect("invite1").to_string();

    // Joiner 1 redeems the single-use invite and receives doc.txt.
    let j1_dir_s = j1_dir.to_string_lossy().into_owned();
    let j1_state_s = j1_state.to_string_lossy().into_owned();
    let j1_out = env
        .run(
            &[
                "join",
                &invite1,
                &j1_dir_s,
                "--once",
                "--state-dir",
                &j1_state_s,
                net[0],
                net[1],
                net[2],
                net[3],
            ],
            None,
        )
        .await;
    assert_ok(&j1_out, "joiner 1 with invite1");
    assert_eq!(
        std::fs::read_to_string(j1_dir.join("doc.txt")).expect("j1 doc.txt"),
        "single-use payload\n"
    );

    // Joiner 2 tries to reuse the exhausted single-use invite -> must fail closed.
    let j2_dir_s = j2_dir.to_string_lossy().into_owned();
    let j2_state_s = j2_state.to_string_lossy().into_owned();
    let j2_fail = env
        .run(
            &[
                "join",
                &invite1,
                &j2_dir_s,
                "--once",
                "--state-dir",
                &j2_state_s,
                net[0],
                net[1],
                net[2],
                net[3],
            ],
            None,
        )
        .await;
    assert!(
        !j2_fail.status.success(),
        "joiner 2 must fail when reusing exhausted single-use invite"
    );
    let j2_err = String::from_utf8_lossy(&j2_fail.stderr).to_lowercase();
    assert!(
        j2_err.contains("denied")
            || j2_err.contains("exhaust")
            || j2_err.contains("used")
            || j2_err.contains("revoked")
            || j2_err.contains("expired")
            || j2_err.contains("unknown")
            || j2_err.contains("rejected"),
        "expected denial/exhaustion error for joiner 2, got: {j2_err}"
    );
    assert!(
        !j2_dir.join("doc.txt").exists(),
        "rejected joiner 2 must not receive host files"
    );

    // Mint a second invite live while host is still running.
    let add_out = env
        .run(
            &[
                "invite",
                "add",
                "--state-dir",
                &host_state_s,
                "--uses",
                "1",
                "--auto-approve",
                "--format",
                "json",
            ],
            None,
        )
        .await;
    assert_ok(&add_out, "riftpipe invite add (live)");
    let add_json: serde_json::Value =
        serde_json::from_slice(&add_out.stdout).expect("parse invite add json");
    let invite2 = add_json["invite"].as_str().expect("invite2").to_string();
    assert!(invite2.starts_with("inv1."), "expected inv1., got {invite2}");

    // Joiner 2 redeems invite2 cleanly.
    let j2_ok = env
        .run(
            &[
                "join",
                &invite2,
                &j2_dir_s,
                "--once",
                "--state-dir",
                &j2_state_s,
                net[0],
                net[1],
                net[2],
                net[3],
            ],
            None,
        )
        .await;
    assert_ok(&j2_ok, "joiner 2 with invite2");
    assert_eq!(
        std::fs::read_to_string(j2_dir.join("doc.txt")).expect("j2 doc.txt"),
        "single-use payload\n"
    );

    // Mint a third invite and test `invite list <share-name>` and `invite revoke <id> <share-name>`
    // when `<share-name>` also exists as a plain non-legacy directory in cwd (verifying registry fallback).
    let add3_out = env
        .run(
            &[
                "invite",
                "add",
                "docs",
                "--uses",
                "1",
                "--auto-approve",
                "--format",
                "json",
            ],
            None,
        )
        .await;
    assert_ok(&add3_out, "riftpipe invite add docs");
    let add3_json: serde_json::Value =
        serde_json::from_slice(&add3_out.stdout).expect("parse invite3 add json");
    let invite3_id = add3_json["inviteId"]
        .as_str()
        .expect("invite3 id")
        .to_string();

    let cwd_with_collision = env.subdir("cwd-collision");
    std::fs::create_dir_all(cwd_with_collision.join("docs")).unwrap();

    let list_out = env
        .run(
            &["invite", "list", "docs", "--json"],
            Some(&cwd_with_collision),
        )
        .await;
    assert_ok(&list_out, "riftpipe invite list docs --json with colliding dir in cwd");
    let invites_before: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("parse invite list json");
    assert!(
        invites_before
            .as_array()
            .expect("invite list array")
            .iter()
            .any(|v| v["id"] == invite3_id),
        "invite3 {invite3_id} missing from invite list: {invites_before}"
    );

    let revoke_out = env
        .run(
            &["invite", "revoke", &invite3_id, "docs"],
            Some(&cwd_with_collision),
        )
        .await;
    assert_ok(&revoke_out, "riftpipe invite revoke <id> docs with colliding dir in cwd");

    let list_after_out = env
        .run(
            &["invite", "list", "docs", "--json"],
            Some(&cwd_with_collision),
        )
        .await;
    assert_ok(&list_after_out, "riftpipe invite list docs --json after revoke");
    let invites_after: serde_json::Value =
        serde_json::from_slice(&list_after_out.stdout).expect("parse invite list json after revoke");
    assert!(
        !invites_after
            .as_array()
            .expect("invite list array")
            .iter()
            .any(|v| v["id"] == invite3_id),
        "revoked invite3 {invite3_id} still present in invite list: {invites_after}"
    );

    let stop_out = env
        .run(&["shares", "stop", "--state-dir", &host_state_s], None)
        .await;
    assert_ok(&stop_out, "stop host");
    assert_eq!(host.wait_exit(Duration::from_secs(15)).await.code(), Some(0));

    env.shutdown().await;
}

// ── Test 5 ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_live_peers_revoke_rotates_epoch_and_blocks_post_revoke_edits() {
    let env = HermeticEnv::new("peers-revoke").await;
    let host_dir = env.subdir("host");
    let ja_dir = env.subdir("joiner-a");
    let jb_dir = env.subdir("joiner-b");
    let host_state = env.subdir("host-state");
    let ja_state = env.subdir("ja-state");
    let jb_state = env.subdir("jb-state");

    std::fs::write(host_dir.join("v1.txt"), "initial v1\n").unwrap();

    let net = env.net_args();
    let host_dir_s = host_dir.to_string_lossy().into_owned();
    let host_state_s = host_state.to_string_lossy().into_owned();
    let mut host = env.spawn_bg(
        &[
            "share",
            &host_dir_s,
            "--uses",
            "2",
            "--auto-approve",
            "--format",
            "json",
            "--state-dir",
            &host_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    let host_json = host.wait_stdout_json(BUDGET).await;
    let invite = host_json["invite"].as_str().expect("invite").to_string();

    let ja_dir_s = ja_dir.to_string_lossy().into_owned();
    let ja_state_s = ja_state.to_string_lossy().into_owned();
    let joiner_a = env.spawn_bg(
        &[
            "join",
            &invite,
            &ja_dir_s,
            "--name",
            "peer-a",
            "--state-dir",
            &ja_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    let jb_dir_s = jb_dir.to_string_lossy().into_owned();
    let jb_state_s = jb_state.to_string_lossy().into_owned();
    let mut joiner_b = env.spawn_bg(
        &[
            "join",
            &invite,
            &jb_dir_s,
            "--name",
            "peer-b",
            "--state-dir",
            &jb_state_s,
            net[0],
            net[1],
            net[2],
            net[3],
        ],
        None,
    );

    wait_file_content(&ja_dir.join("v1.txt"), "initial v1\n", BUDGET, "joiner A v1.txt").await;
    wait_file_content(&jb_dir.join("v1.txt"), "initial v1\n", BUDGET, "joiner B v1.txt").await;

    // Identify A and B device IDs from their persisted device keys so we target A then B deterministically.
    let dev_a = riftpipe::sync::mesh::load_or_create_device(&ja_state).expect("load A device key");
    let dev_b = riftpipe::sync::mesh::load_or_create_device(&jb_state).expect("load B device key");
    let a_hex = hex_bytes(&dev_a.id());
    let b_hex = hex_bytes(&dev_b.id());
    let a_prefix = &a_hex[..12];
    let b_prefix = &b_hex[..12];

    // Verify `peers list --json` shows all 3 members (founder + A + B).
    let peers_before_out = env
        .run(
            &["peers", "list", "--state-dir", &host_state_s, "--json"],
            None,
        )
        .await;
    assert_ok(&peers_before_out, "riftpipe peers list --json (before revoke)");
    let peers_before: serde_json::Value =
        serde_json::from_slice(&peers_before_out.stdout).expect("parse peers list json");
    let members_before = peers_before["members"].as_array().expect("members array");
    assert_eq!(
        members_before.len(),
        3,
        "expected 3 members (founder + A + B), got: {peers_before}"
    );
    assert!(members_before.iter().any(|m| m["device_id"] == a_hex));
    assert!(members_before.iter().any(|m| m["device_id"] == b_hex));
    let epoch_before = peers_before["epoch"].as_u64().expect("epoch_before");

    // Live revoke A by 12-char device ID prefix while host is running.
    let revoke_a = env
        .run(
            &["peers", "revoke", a_prefix, "--state-dir", &host_state_s],
            None,
        )
        .await;
    assert_ok(&revoke_a, "riftpipe peers revoke A (live)");

    let peers_after_a_out = env
        .run(
            &["peers", "list", "--state-dir", &host_state_s, "--json"],
            None,
        )
        .await;
    assert_ok(&peers_after_a_out, "riftpipe peers list --json (after live revoke A)");
    let peers_after_a: serde_json::Value =
        serde_json::from_slice(&peers_after_a_out.stdout).expect("parse peers list json after A");
    let members_after_a = peers_after_a["members"].as_array().expect("members array");
    assert_eq!(
        members_after_a.len(),
        2,
        "expected 2 members after revoking A, got: {peers_after_a}"
    );
    assert!(
        !members_after_a.iter().any(|m| m["device_id"] == a_hex),
        "revoked peer A still listed: {peers_after_a}"
    );
    let epoch_after = peers_after_a["epoch"].as_u64().expect("epoch_after");
    assert!(
        epoch_after > epoch_before,
        "expected epoch rotation ({epoch_after} > {epoch_before})"
    );

    // Host writes post-revoke file: B must receive it; revoked A must never receive it.
    std::fs::write(host_dir.join("secret_after_revoke.txt"), "post-revoke-only").unwrap();
    wait_file_content(
        &jb_dir.join("secret_after_revoke.txt"),
        "post-revoke-only",
        BUDGET,
        "joiner B post-revoke file",
    )
    .await;

    // Brief negative-assertion window after B has already converged.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !ja_dir.join("secret_after_revoke.txt").exists(),
        "revoked peer A must not receive post-revoke edits"
    );

    // Stop host cleanly, then exercise offline `peers revoke <B_prefix>`.
    let stop_host = env
        .run(&["shares", "stop", "--state-dir", &host_state_s], None)
        .await;
    assert_ok(&stop_host, "stop host before offline revoke");
    assert_eq!(host.wait_exit(Duration::from_secs(15)).await.code(), Some(0));

    // Stop joiners so no background processes linger during offline revoke.
    let _ = env
        .run(&["shares", "stop", "--state-dir", &jb_state_s], None)
        .await;
    let _ = joiner_b.wait_exit(Duration::from_secs(15)).await;
    drop(joiner_a);

    let revoke_b = env
        .run(
            &["peers", "revoke", b_prefix, "--state-dir", &host_state_s],
            None,
        )
        .await;
    assert_ok(&revoke_b, "riftpipe peers revoke B (offline)");

    let peers_final_out = env
        .run(
            &["peers", "list", "--state-dir", &host_state_s, "--json"],
            None,
        )
        .await;
    assert_ok(&peers_final_out, "riftpipe peers list --json (after offline revoke B)");
    let peers_final: serde_json::Value =
        serde_json::from_slice(&peers_final_out.stdout).expect("parse final peers list json");
    let members_final = peers_final["members"].as_array().expect("members array");
    assert_eq!(
        members_final.len(),
        1,
        "expected only founder remaining, got: {peers_final}"
    );
    assert_eq!(members_final[0]["founder"], true);
    assert_eq!(
        peers_final["epoch"].as_u64(),
        Some(epoch_after + 1),
        "offline revoke must rotate epoch by 1: {peers_final}"
    );

    env.shutdown().await;
}

// ── Share 6/7: --server, --offline, and pickup revocation CLI UX tests ───────

fn isolated_cli_cmd(config_dir: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.env("RIFTPIPE_CONFIG_DIR", config_dir)
        .env("RIFTPIPE_KEYSTORE", "file")
        .env("RIFTPIPE_PORTMAPPER", "off")
        .env_remove("RIFTPIPE_IROH_RELAY")
        .env_remove("RIFTPIPE_IROH_PKARR")
        .env_remove("RIFTPIPE_SERVER")
        .env_remove("RIFTPIPE_SERVER_TOKEN")
        .env_remove("SERVER_ADMIN_TOKEN")
        .env_remove("RIFTPIPE_ALLOW_DEV_SERVER_URLS");
    cmd
}

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "riftpipe-share-ux-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&root).expect("create temp test dir");
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn share_help_lists_server_and_offline_flags() {
    let tmp = TempTestDir::new("share-help");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    let out = isolated_cli_cmd(&cfg)
        .args(["share", "--help"])
        .output()
        .expect("run riftpipe share --help");
    assert_eq!(out.status.code(), Some(0));
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for flag in ["--server", "--server-token", "--no-server", "--offline"] {
        assert!(
            combined.contains(flag),
            "expected {flag} in `riftpipe share --help`, got:\n{combined}"
        );
    }
}

#[test]
fn join_help_lists_server_flag() {
    let tmp = TempTestDir::new("join-help");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    let out = isolated_cli_cmd(&cfg)
        .args(["join", "--help"])
        .output()
        .expect("run riftpipe join --help");
    assert_eq!(out.status.code(), Some(0));
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("--server"),
        "expected --server in `riftpipe join --help`, got:\n{combined}"
    );
}

#[test]
fn share_offline_without_server_exits_2() {
    let tmp = TempTestDir::new("offline-no-server");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let sample = tmp.path().join("doc.txt");
    std::fs::write(&sample, "hello").unwrap();

    let out = isolated_cli_cmd(&cfg)
        .args(["share", sample.to_str().unwrap(), "--offline"])
        .output()
        .expect("run riftpipe share --offline without server");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--offline") && stderr.contains("server"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn share_offline_mode_drop_exits_2() {
    let tmp = TempTestDir::new("offline-drop");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let sample = tmp.path().join("doc.txt");
    std::fs::write(&sample, "hello").unwrap();

    let out = isolated_cli_cmd(&cfg)
        .args([
            "share",
            sample.to_str().unwrap(),
            "--server",
            "https://sync.example.com",
            "--offline",
            "--mode",
            "drop",
        ])
        .output()
        .expect("run riftpipe share --offline --mode drop");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn share_offline_service_exits_2() {
    let tmp = TempTestDir::new("offline-service");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let sample = tmp.path().join("doc.txt");
    std::fs::write(&sample, "hello").unwrap();

    let out = isolated_cli_cmd(&cfg)
        .args([
            "share",
            sample.to_str().unwrap(),
            "--server",
            "https://sync.example.com",
            "--offline",
            "--service",
        ])
        .output()
        .expect("run riftpipe share --offline --service");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    // Also verify --offline + --resume exits 2.
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let out_resume = isolated_cli_cmd(&cfg)
        .args([
            "share",
            "--resume",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--server",
            "https://sync.example.com",
            "--offline",
        ])
        .output()
        .expect("run riftpipe share --offline --resume");
    assert_eq!(
        out_resume.status.code(),
        Some(2),
        "expected exit code 2 for --offline --resume, got {:?}\nstderr: {}",
        out_resume.status.code(),
        String::from_utf8_lossy(&out_resume.stderr)
    );
}

#[test]
fn share_plaintext_http_non_loopback_exits_2() {
    let tmp = TempTestDir::new("plaintext-http");
    let cfg = tmp.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let sample = tmp.path().join("doc.txt");
    std::fs::write(&sample, "hello").unwrap();

    let out = isolated_cli_cmd(&cfg)
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args([
            "share",
            sample.to_str().unwrap(),
            "--server",
            "http://example.com:8080",
            "--offline",
        ])
        .output()
        .expect("run riftpipe share with non-loopback http://");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("http://") || stderr.contains("loopback"),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
async fn share_offline_end_to_end_cli_roundtrip() {
    let tmp = TempTestDir::new("offline-e2e");
    let host_cfg = tmp.path().join("host-config");
    let join_cfg = tmp.path().join("join-config");
    let server_data = tmp.path().join("server-data");
    let host_dir = tmp.path().join("host-files");
    let dest1 = tmp.path().join("dest1");
    let dest2 = tmp.path().join("dest2");
    let dest3 = tmp.path().join("dest3");
    for d in [&host_cfg, &join_cfg, &server_data, &host_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Create a large file (> DEFAULT_LARGE_FILE_THRESHOLD = 512 KiB) so chunked blob upload/download is exercised.
    let large_len: usize = 600 * 1024 + 137;
    let large_bytes: Vec<u8> = (0..large_len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8)
        .collect();
    let large_file = host_dir.join("large-archive.bin");
    std::fs::write(&large_file, &large_bytes).unwrap();

    let admin_token = "a".repeat(48);
    let deposit_token = "d".repeat(48);
    let storage_key = "5a".repeat(32);

    // Spawn a real `riftpipe server` on an ephemeral port (PORT=0) with isolated DATA_DIR.
    let mut srv_cmd = isolated_cli_cmd(&host_cfg);
    srv_cmd
        .args(["server"])
        .env("ADMIN_TOKEN", &admin_token)
        .env("SERVER_DEPOSIT_TOKEN", &deposit_token)
        .env("SERVER_STORAGE_KEY", &storage_key)
        .env("DATA_DIR", &server_data)
        .env("PORT", "0")
        .env("ALLOW_DEV_URLS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut server = ChildGuard::new(
        srv_cmd.spawn().expect("spawn riftpipe server"),
        "riftpipe server".to_string(),
    );

    // Wait for `[server] listening on http://...:<port>` on stderr.
    let deadline = Instant::now() + Duration::from_secs(15);
    let server_url = loop {
        let stderr = server.stderr_snapshot();
        if let Some(pos) = stderr.find("[server] listening on http://") {
            let after = &stderr[pos + "[server] listening on http://".len()..];
            if let Some(addr_token) = after.split_whitespace().next() {
                if let Some((_, port_str)) = addr_token.rsplit_once(':') {
                    let port: u16 = port_str
                        .parse()
                        .unwrap_or_else(|e| panic!("invalid server port {port_str:?}: {e}"));
                    break format!("http://127.0.0.1:{port}");
                }
            }
        }
        if let Some(status) = server.try_exit_status() {
            panic!(
                "riftpipe server exited early ({status}):\nstdout:\n{}\nstderr:\n{stderr}",
                server.stdout_snapshot()
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for riftpipe server to listen:\nstderr:\n{stderr}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 1. Deposit large file offline via CLI (`--offline --format json`); must exit 0 immediately.
    let mut share_cmd = isolated_cli_cmd(&host_cfg);
    share_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .env("RIFTPIPE_SERVER_TOKEN", &deposit_token)
        .args([
            "share",
            large_file.to_str().unwrap(),
            "--server",
            &server_url,
            "--offline",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let share_out = ChildGuard::new(
        share_cmd.spawn().expect("spawn riftpipe share --offline"),
        "riftpipe share --offline".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&share_out, "riftpipe share --offline --format json");

    let share_json: serde_json::Value = serde_json::from_slice(&share_out.stdout)
        .unwrap_or_else(|e| {
            panic!(
                "parse share --offline json: {e}\nstdout:\n{}",
                String::from_utf8_lossy(&share_out.stdout)
            )
        });
    assert_eq!(share_json["offline"], true);
    assert_eq!(share_json["serverUrl"], server_url);
    assert!(share_json["pickupId"].as_str().is_some());
    let invite = share_json["invite"]
        .as_str()
        .expect("invite field in share json")
        .to_string();
    let share_id = share_json["shareId"]
        .as_str()
        .expect("shareId field in share json")
        .to_string();
    assert!(
        invite.starts_with(&format!("{server_url}/#inv1.")),
        "expected invite URL with embedded server URL, got: {invite}"
    );

    // Verify `riftpipe shares list --json` reports the offline share cleanly (no bogus PID).
    let list_out = isolated_cli_cmd(&host_cfg)
        .args(["shares", "list", "--json"])
        .output()
        .expect("run riftpipe shares list --json");
    assert_ok(&list_out, "riftpipe shares list --json");
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_out.stdout).expect("parse shares list json");
    let listed = list_json
        .as_array()
        .expect("shares list array")
        .iter()
        .find(|e| e["id"].as_str() == Some(share_id.as_str()))
        .expect("offline share should be listed");
    assert_eq!(listed["running"], false);
    assert!(listed.get("pid").is_none() || listed["pid"].is_null());

    // 2. First joiner picks up the offline share (with no server token needed) and verifies exact bytes.
    let mut join1_cmd = isolated_cli_cmd(&join_cfg);
    join1_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["join", &invite, dest1.to_str().unwrap(), "--once"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let join1_out = ChildGuard::new(
        join1_cmd.spawn().expect("spawn riftpipe join (first)"),
        "riftpipe join (first)".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&join1_out, "first riftpipe join --once");
    let join1_stdout = String::from_utf8_lossy(&join1_out.stdout);
    assert!(
        join1_stdout.contains("Picked up offline share"),
        "expected pickup summary on stdout, got:\n{join1_stdout}"
    );

    let received = std::fs::read(dest1.join("large-archive.bin"))
        .expect("read picked up large-archive.bin");
    assert_eq!(
        received.len(),
        large_bytes.len(),
        "picked up file length mismatch"
    );
    assert_eq!(received, large_bytes, "picked up file bytes mismatch");

    // 3. Second joiner with the same single-use invite must fail (non-zero exit code).
    let mut join2_cmd = isolated_cli_cmd(&join_cfg);
    join2_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["join", &invite, dest2.to_str().unwrap(), "--once"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let join2_out = ChildGuard::new(
        join2_cmd.spawn().expect("spawn riftpipe join (second)"),
        "riftpipe join (second)".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert!(
        !join2_out.status.success(),
        "second join on single-use offline pickup must fail, but succeeded:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&join2_out.stdout),
        String::from_utf8_lossy(&join2_out.stderr)
    );

    // 4. Deposit a second offline pickup, revoke it via `riftpipe shares stop <id>`, and verify join fails.
    let revoke_file = host_dir.join("revoke-me.txt");
    std::fs::write(&revoke_file, "should be revoked before pickup").unwrap();

    let mut share2_cmd = isolated_cli_cmd(&host_cfg);
    share2_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .env("RIFTPIPE_SERVER_TOKEN", &deposit_token)
        .args([
            "share",
            revoke_file.to_str().unwrap(),
            "--server",
            &server_url,
            "--offline",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let share2_out = ChildGuard::new(
        share2_cmd.spawn().expect("spawn second riftpipe share --offline"),
        "riftpipe share --offline (second)".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&share2_out, "second riftpipe share --offline --format json");
    let share2_json: serde_json::Value =
        serde_json::from_slice(&share2_out.stdout).expect("parse second share json");
    let share2_id = share2_json["shareId"].as_str().unwrap().to_string();
    let pickup2_id = share2_json["pickupId"].as_str().unwrap().to_string();
    let invite2 = share2_json["invite"].as_str().unwrap().to_string();

    // Stop/revoke without RIFTPIPE_SERVER_TOKEN (proving locally sealed revoke_secret works).
    let mut stop_cmd = isolated_cli_cmd(&host_cfg);
    stop_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["shares", "stop", &share2_id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let stop_out = ChildGuard::new(
        stop_cmd.spawn().expect("spawn riftpipe shares stop"),
        "riftpipe shares stop".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&stop_out, "riftpipe shares stop <offline_share_id>");
    let stop_stdout = String::from_utf8_lossy(&stop_out.stdout);
    assert!(
        stop_stdout.contains(&format!("Revoked offline pickup {pickup2_id}")),
        "expected revoke confirmation on stdout, got:\n{stop_stdout}"
    );

    // Registry entry should be removed after revocation.
    let list2_out = isolated_cli_cmd(&host_cfg)
        .args(["shares", "list", "--json"])
        .output()
        .expect("run riftpipe shares list --json after revoke");
    assert_ok(&list2_out, "riftpipe shares list --json after revoke");
    let list2_json: serde_json::Value =
        serde_json::from_slice(&list2_out.stdout).expect("parse shares list json after revoke");
    assert!(
        !list2_json
            .as_array()
            .expect("shares list array")
            .iter()
            .any(|e| e["id"].as_str() == Some(share2_id.as_str())),
        "revoked offline share should be removed from shares.toml: {list2_json}"
    );

    // Subsequent join on the revoked invite must fail.
    let mut join3_cmd = isolated_cli_cmd(&join_cfg);
    join3_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["join", &invite2, dest3.to_str().unwrap(), "--once"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let join3_out = ChildGuard::new(
        join3_cmd.spawn().expect("spawn riftpipe join (revoked)"),
        "riftpipe join (revoked)".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert!(
        !join3_out.status.success(),
        "join on revoked offline pickup must fail, but succeeded:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&join3_out.stdout),
        String::from_utf8_lossy(&join3_out.stderr)
    );

    drop(server);
}

#[tokio::test]
async fn share_offline_joiner_stop_does_not_revoke_server_pickup() {
    let tmp = TempTestDir::new("offline-joiner-stop");
    let host_cfg = tmp.path().join("host-cfg");
    let join1_cfg = tmp.path().join("join1-cfg");
    let join2_cfg = tmp.path().join("join2-cfg");
    let server_data = tmp.path().join("server-data");
    let src_dir = tmp.path().join("host-files");
    let dest1 = tmp.path().join("dest1");
    let dest2 = tmp.path().join("dest2");
    for d in [
        &host_cfg,
        &join1_cfg,
        &join2_cfg,
        &server_data,
        &src_dir,
        &dest1,
        &dest2,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let src_file = src_dir.join("multi.txt");
    let payload = b"shared across two offline joiners\n";
    std::fs::write(&src_file, payload).unwrap();

    let admin_token = "a".repeat(48);
    let deposit_token = "d".repeat(48);
    let storage_key = "5a".repeat(32);

    let mut srv_cmd = isolated_cli_cmd(&host_cfg);
    srv_cmd
        .args(["server"])
        .env("ADMIN_TOKEN", &admin_token)
        .env("SERVER_DEPOSIT_TOKEN", &deposit_token)
        .env("SERVER_STORAGE_KEY", &storage_key)
        .env("DATA_DIR", &server_data)
        .env("PORT", "0")
        .env("ALLOW_DEV_URLS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut server = ChildGuard::new(
        srv_cmd.spawn().expect("spawn riftpipe server"),
        "riftpipe server".to_string(),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let server_url = loop {
        let stderr = server.stderr_snapshot();
        if let Some(pos) = stderr.find("[server] listening on http://") {
            let after = &stderr[pos + "[server] listening on http://".len()..];
            if let Some(addr_token) = after.split_whitespace().next() {
                if let Some((_, port_str)) = addr_token.rsplit_once(':') {
                    let port: u16 = port_str
                        .parse()
                        .unwrap_or_else(|e| panic!("invalid server port {port_str:?}: {e}"));
                    break format!("http://127.0.0.1:{port}");
                }
            }
        }
        if let Some(status) = server.try_exit_status() {
            panic!(
                "riftpipe server exited early ({status}):\nstdout:\n{}\nstderr:\n{stderr}",
                server.stdout_snapshot()
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for riftpipe server to listen:\nstderr:\n{stderr}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 1. Host deposits a multi-use (--uses 2) offline pickup.
    let mut host_cmd = isolated_cli_cmd(&host_cfg);
    host_cmd
        .env("RIFTPIPE_SERVER_TOKEN", &deposit_token)
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args([
            "share",
            src_file.to_str().unwrap(),
            "--server",
            &server_url,
            "--offline",
            "--uses",
            "2",
            "--format",
            "json",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let host_out = ChildGuard::new(
        host_cmd
            .spawn()
            .expect("spawn riftpipe share --offline --uses 2"),
        "riftpipe share --offline --uses 2".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&host_out, "riftpipe share --offline --uses 2");
    let share_json: serde_json::Value =
        serde_json::from_slice(&host_out.stdout).expect("parse host share json");
    let invite = share_json["invite"]
        .as_str()
        .expect("invite field")
        .to_string();

    // 2. Joiner 1 claims the pickup.
    let mut join1_cmd = isolated_cli_cmd(&join1_cfg);
    join1_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["join", &invite, dest1.to_str().unwrap(), "--once"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let join1_out = ChildGuard::new(
        join1_cmd.spawn().expect("spawn joiner 1"),
        "joiner 1".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&join1_out, "joiner 1 offline pickup");
    assert_eq!(std::fs::read(dest1.join("multi.txt")).unwrap(), payload);

    // Find joiner 1's registered share ID.
    let list1_out = isolated_cli_cmd(&join1_cfg)
        .args(["shares", "list", "--json"])
        .output()
        .expect("joiner 1 shares list");
    assert_ok(&list1_out, "joiner 1 shares list");
    let list1_json: serde_json::Value =
        serde_json::from_slice(&list1_out.stdout).expect("parse joiner 1 shares list");
    let joiner_share_id = list1_json
        .as_array()
        .expect("shares list array")
        .iter()
        .find(|e| e["role"].as_str() == Some("joiner"))
        .and_then(|e| e["id"].as_str())
        .expect("joiner offline share entry")
        .to_string();

    // 3. Joiner 1 runs `riftpipe shares stop <id>` WITH admin RIFTPIPE_SERVER_TOKEN set.
    //    Must remove only joiner 1's local record and NOT revoke the host's pickup on the server.
    let mut stop_cmd = isolated_cli_cmd(&join1_cfg);
    stop_cmd
        .env("RIFTPIPE_SERVER_TOKEN", &admin_token)
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["shares", "stop", &joiner_share_id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let stop_out = ChildGuard::new(
        stop_cmd.spawn().expect("spawn joiner 1 shares stop"),
        "joiner 1 shares stop".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&stop_out, "joiner 1 shares stop");
    let stop_stdout = String::from_utf8_lossy(&stop_out.stdout);
    assert!(
        !stop_stdout.contains("Revoked offline pickup"),
        "joiner stop must not claim server revocation, got:\n{stop_stdout}"
    );
    assert!(
        stop_stdout.contains("Removed local offline share record"),
        "expected local-only removal message, got:\n{stop_stdout}"
    );

    // Joiner 1's local registry entry must be removed.
    let list1_after = isolated_cli_cmd(&join1_cfg)
        .args(["shares", "list", "--json"])
        .output()
        .expect("joiner 1 shares list after stop");
    assert_ok(&list1_after, "joiner 1 shares list after stop");
    let list1_after_json: serde_json::Value =
        serde_json::from_slice(&list1_after.stdout).expect("parse joiner 1 shares list after stop");
    assert!(
        !list1_after_json
            .as_array()
            .expect("shares list array")
            .iter()
            .any(|e| e["id"].as_str() == Some(joiner_share_id.as_str())),
        "joiner share entry should be removed locally: {list1_after_json}"
    );

    // 4. Joiner 2 must STILL be able to claim the second use of the host's pickup!
    let mut join2_cmd = isolated_cli_cmd(&join2_cfg);
    join2_cmd
        .env("RIFTPIPE_ALLOW_DEV_SERVER_URLS", "1")
        .args(["join", &invite, dest2.to_str().unwrap(), "--once"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let join2_out = ChildGuard::new(
        join2_cmd.spawn().expect("spawn joiner 2"),
        "joiner 2".to_string(),
    )
    .wait_output(CMD_TIMEOUT)
    .await;
    assert_ok(&join2_out, "joiner 2 offline pickup after joiner 1 stop");
    assert_eq!(std::fs::read(dest2.join("multi.txt")).unwrap(), payload);

    drop(server);
}
