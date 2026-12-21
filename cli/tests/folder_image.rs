//! REAL integration test for folder-mode image sync: two `riftpipe` CLI
//! processes (`pipe share` / `pipe join`) over real iroh, each editing a different
//! tile of a shared PNG while the other side is paused, converging once both
//! resume. Mirrors `tests/mesh.rs`'s `KillOnDrop` / `spawn_cli` / `cli_log` /
//! `wait_until` shape.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(90);

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-folder-image-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// A spawned `riftpipe` CLI process, killed (SIGKILL) and reaped when
/// dropped — so a failed assertion or timeout never leaves it running.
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
    std::env::temp_dir().join(format!("riftpipe-folder-image-{}-{tag}.log", std::process::id()))
}

/// Poll `ok` every `every` until it holds; panic after [`BUDGET`].
fn wait_until(what: &str, every: Duration, mut ok: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !ok() {
        assert!(start.elapsed() < BUDGET, "timed out waiting until {what}");
        std::thread::sleep(every);
    }
}

/// A solid-color `w × h` PNG.
fn solid_png(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
    let mut px = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w as usize * h as usize) {
        px.extend_from_slice(&c);
    }
    riftpipe_core::file_types::binary::image::encode_rgba(w, h, &px)
}

/// A solid-color `w × h` PNG with the rectangle `[x0,x1) × [y0,y1)` filled `c`.
fn solid_png_with_tile(w: u32, h: u32, base: [u8; 4], (x0, y0, x1, y1): (u32, u32, u32, u32), c: [u8; 4]) -> Vec<u8> {
    let mut px = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w as usize * h as usize) {
        px.extend_from_slice(&base);
    }
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (((y * w) + x) * 4) as usize;
            px[idx..idx + 4].copy_from_slice(&c);
        }
    }
    riftpipe_core::file_types::binary::image::encode_rgba(w, h, &px)
}

const WHITE: [u8; 4] = [255, 255, 255, 255];

/// Two CLI folder peers (`pipe share <a>` / `pipe join <ticket> <b>`), both pausing
/// while they each edit a different tile of the shared PNG, converge to both
/// edits once resumed.
#[test]
fn cli_folder_merges_png_tile_edits_from_both_sides() {
    let a = dir("a");
    let b = dir("b");
    let manifest = "default = \"rsync-file\"\n[[rule]]\nglob = \"**/*.png\"\nalgo = \"image\"\n";
    std::fs::write(a.join("riftpipe.toml"), manifest).unwrap();
    std::fs::write(b.join("riftpipe.toml"), manifest).unwrap();
    std::fs::write(a.join("pic.png"), solid_png(128, 128, WHITE)).unwrap();

    let ticket_path = PathBuf::from(format!("{}.ticket", a.display()));
    let _ = std::fs::remove_file(&ticket_path);

    let log_a = cli_log("share");
    let log_b = cli_log("join");
    let share = spawn_cli(&["pipe".as_ref(), "share".as_ref(), a.as_os_str()], &log_a);
    wait_until("the share ticket is written", Duration::from_millis(100), || {
        std::fs::metadata(&ticket_path).is_ok_and(|m| m.len() > 0)
    });
    let ticket = std::fs::read_to_string(&ticket_path).unwrap();

    let join = spawn_cli(&["pipe".as_ref(), "join".as_ref(), ticket.trim().as_ref(), b.as_os_str()], &log_b);
    wait_until("B receives the base image", Duration::from_millis(200), || {
        std::fs::read(b.join("pic.png"))
            .ok()
            .and_then(|bytes| riftpipe_core::file_types::binary::image::decode_rgba(&bytes))
            .is_some_and(|img| img.w == 128 && img.h == 128)
    });
    std::thread::sleep(Duration::from_secs(1));

    // Pause both processes (the stop must stay under ~1s — QUIC idle timeout)
    // while each side edits a different tile on disk.
    let stop = |child: &KillOnDrop| {
        let _ = std::process::Command::new("kill").args(["-STOP", &child.0.id().to_string()]).status();
    };
    let cont = |child: &KillOnDrop| {
        let _ = std::process::Command::new("kill").args(["-CONT", &child.0.id().to_string()]).status();
    };
    stop(&share);
    stop(&join);

    std::fs::write(a.join("pic.png"), solid_png_with_tile(128, 128, WHITE, (0, 0, 64, 64), [255, 0, 0, 255])).unwrap();
    std::fs::write(b.join("pic.png"), solid_png_with_tile(128, 128, WHITE, (64, 64, 128, 128), [0, 0, 255, 255]))
        .unwrap();

    cont(&share);
    cont(&join);

    let converged = |path: &PathBuf| {
        std::fs::read(path).ok().and_then(|bytes| riftpipe_core::file_types::binary::image::decode_rgba(&bytes)).is_some_and(|img| {
            let px = |x: u32, y: u32| -> [u8; 4] {
                let idx = (((y * img.w) + x) * 4) as usize;
                [img.px[idx], img.px[idx + 1], img.px[idx + 2], img.px[idx + 3]]
            };
            px(10, 10) == [255, 0, 0, 255] && px(70, 70) == [0, 0, 255, 255]
        })
    };
    wait_until("both tiles merge on both sides", Duration::from_millis(200), || {
        converged(&a.join("pic.png")) && converged(&b.join("pic.png"))
    });

    std::fs::remove_dir_all(&a).ok();
    std::fs::remove_dir_all(&b).ok();
    let _ = std::fs::remove_file(&ticket_path);
}
