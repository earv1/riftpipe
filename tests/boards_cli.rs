//! `riftpipe boards <list|host|join|remove|link>`: CLI integration tests.

use std::path::{Path, PathBuf};
use std::process::Command;

use riftpipe::boards::list::fallback_slug;
use riftpipe::boards::meta::read_name;
use riftpipe::sync::mesh::encode_ticket;
use riftpipe_core::crypto::topic_from_secret;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-boards-cli-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn boards(cfg: &Path, root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_riftpipe"))
        .arg("boards")
        .args(args)
        .env("RIFTPIPE_CONFIG_DIR", cfg)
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
    assert!(root.join("alpha/.riftpipe-host").is_file());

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
    let ticket = encode_ticket(&secret, &addr);
    let url = format!("https://x/?b=client-x#{ticket}");
    let (out, err, code) = boards(&cfg, &root, &["join", &url]);
    assert_eq!(code, Some(0), "stderr: {err}");
    assert!(out.contains("joined board “client-x”"));
    assert!(root.join("client-x").is_dir());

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
    let ticket2 = encode_ticket(&secret2, &addr2);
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
        (&["status", "--json"][..], "status", "--json"),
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
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .spawn()
        .unwrap();

    let status_path = cfg.join(riftpipe::boards::cmd::RUN_STATUS_FILE);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&status_path) {
            if let Ok(st) = serde_json::from_str::<riftpipe::boards::cmd::RunStatus>(&text) {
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

    let _ = child.kill();
    let _ = child.wait();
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
        .env("RIFTPIPE_BOARDS_DIR", &root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    let expected = format!("no auth state in {}", root.join("alpha").display());
    assert!(stderr.contains(&expected), "stderr: {stderr}");

    let _ = std::fs::remove_dir_all(&base);
}
