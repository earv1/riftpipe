//! Headless-Neovim bridge tests (`nvim/test/`). Each test skips — passes with a
//! note — when `nvim` isn't on PATH. The e2e is `#[ignore]`d (two nvims + real
//! loopback iroh, ~1 min): `cargo test --test nvim_bridge -- --include-ignored`.
use std::path::Path;
use std::process::Command;

fn nvim_available() -> bool {
    Command::new("nvim").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn run_lua(script: &str, riftpipe_bin: Option<&str>) {
    let mut cmd = Command::new("nvim");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("cli crate lives under workspace root");
    cmd.args(["--headless", "-u", "NONE", "-l", script]).current_dir(repo_root);
    if let Some(bin) = riftpipe_bin {
        cmd.env("RIFTPIPE_BIN", bin);
    }
    let out = cmd.output().expect("spawn nvim");
    println!("{}", String::from_utf8_lossy(&out.stdout));
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{script} failed");
}

#[test]
fn nvim_bridge_unit() {
    if !nvim_available() {
        eprintln!("skipping: nvim not on PATH");
        return;
    }
    run_lua("nvim/test/unit.lua", None);
}

#[test]
#[ignore = "two headless nvims + real loopback iroh (~1 min); run with --include-ignored"]
fn nvim_bridge_e2e() {
    if !nvim_available() {
        eprintln!("skipping: nvim not on PATH");
        return;
    }
    run_lua("nvim/test/e2e.lua", Some(env!("CARGO_BIN_EXE_riftpipe")));
}
