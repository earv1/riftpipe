//! Live admin commands for a running `connect … --restricted` peer. The filesystem is
//! the interface: `riftpipe revoke|grant <dir> <id>` and `riftpipe access <dir> <mode>`
//! append a line to the dotfile `<dir>/.riftpipe-control` (machine-local — dot-paths never
//! sync) and the running mesh loop polls it. The running peer also writes [`STATE_FILE`]
//! (its pending requests, members and access mode), which the `requests`/`members`/
//! `approve`/`access` verbs read.

use std::io::Write;

use riftpipe_core::security::epoch::AccessMode;
use std::path::{Path, PathBuf};

pub const CONTROL_FILE: &str = ".riftpipe-control";

/// Machine-local snapshot of a running restricted peer's auth state (device ids,
/// names, roles and safety codes — never keys, never synced). Written by the
/// mesh loop only when it changed, stamped with the writer's `pid` and
/// `updatedAt` (unix seconds, the last change); removed when the loop ends.
/// Read by the `requests`/`members`/`approve` CLI verbs; whether its writer is
/// still running is [`peer_running`], not the file's age.
pub const STATE_FILE: &str = ".riftpipe-auth.json";

/// Locked by a running mesh peer for its whole session ([`lock_peer`]), so the CLI can tell a
/// live peer's [`STATE_FILE`] from a crashed one's leftover without the peer rewriting
/// anything on a timer. A dot-file: never synced.
pub const PEER_LOCK_FILE: &str = ".riftpipe-peer.lock";

/// Take an exclusive OS advisory lock on `path` (created if absent) and keep it for as long as
/// the returned file lives; the kernel releases it however the process ends. `Ok(None)` when
/// another process holds it.
pub fn hold_lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// [`hold_lock`], retrying a busy lock for a second: a [`lock_held`] probe (riftboard runs one on
/// every write) holds it for an instant. `Ok(None)` when it's still held after that.
pub fn hold_lock_retrying(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    for _ in 0..9 {
        if let Some(f) = hold_lock(path)? {
            return Ok(Some(f));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    hold_lock(path)
}

/// Whether some process holds the [`hold_lock`] lock on `path` (false when it doesn't exist).
/// Probes with a shared lock, so concurrent probes never see each other as a holder.
pub fn lock_held(path: &Path) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock))
}

/// The running peer's [`PEER_LOCK_FILE`] lock on `dir`, for the session's lifetime. `None` (with
/// a warning) when it can't be taken — then `requests`/`members` call the peer stale. A
/// [`peer_running`] probe holds the lock for an instant, so a busy lock is retried for a second.
pub fn lock_peer(dir: &Path) -> Option<std::fs::File> {
    let path = dir.join(PEER_LOCK_FILE);
    match hold_lock_retrying(&path) {
        Ok(Some(f)) => Some(f),
        Ok(None) => {
            eprintln!("[auth] {} is held by another process — is a second peer running on this dir?", path.display());
            None
        }
        Err(e) => {
            eprintln!("[auth] can't lock {}: {e}", path.display());
            None
        }
    }
}

/// Whether a mesh peer is running on `dir` (it holds `dir`'s [`PEER_LOCK_FILE`]).
pub fn peer_running(dir: &Path) -> bool {
    lock_held(&dir.join(PEER_LOCK_FILE))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Grant([u8; 32]),
    Revoke([u8; 32]),
    Approve([u8; 32]),
    /// Move the general-access dial (`access <restricted|viewer|editor>`).
    Access(AccessMode),
    /// Creator-signed delegation to broadcast for claiming (`delegate-claim <d1.…>`).
    DelegateClaim(riftpipe_core::security::identity::ClaimDelegation),
    /// Creator claims the board itself (`claim` or `claim-force`).
    Claim { force: bool },
    /// Trigger an immediate paced full resend + digest check (`resync`).
    Resync,
    /// Request the running mesh peer to shut down cleanly (`stop`).
    Stop,
}

/// Parse 64 hex chars into a 32-byte array.
fn hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// `revoke <64 hex>` | `grant <64 hex>` | `approve <64 hex>` |
/// `access <restricted|viewer|editor>` | `delegate-claim <d1.…>` | `claim` | `claim-force`
/// (surrounding whitespace ok).
pub fn parse_line(line: &str) -> Option<Command> {
    let line = line.trim();
    let mut parts = line.split_whitespace();
    let verb = parts.next()?;
    let Some(arg) = parts.next() else {
        return match verb {
            "claim" => Some(Command::Claim { force: false }),
            "claim-force" => Some(Command::Claim { force: true }),
            "resync" => Some(Command::Resync),
            "stop" => Some(Command::Stop),
            _ => None,
        };
    };
    if parts.next().is_some() {
        return None;
    }
    if verb == "access" {
        return AccessMode::parse(arg).map(Command::Access);
    }
    if verb == "delegate-claim" {
        return riftpipe_core::security::identity::ClaimDelegation::decode_token(arg).map(Command::DelegateClaim);
    }
    let id = hex32(arg)?;
    match verb {
        "revoke" => Some(Command::Revoke(id)),
        "grant" => Some(Command::Grant(id)),
        "approve" => Some(Command::Approve(id)),
        _ => None,
    }
}

/// Append `"{verb} {hex_id}\n"` to `<dir>/.riftpipe-control` (create if absent).
/// The line goes out in one `write` on an O_APPEND file, so concurrent appenders
/// (the CLI and the npm wrapper, say) can't interleave inside a line.
pub fn append(dir: &Path, verb: &str, hex_id: &str) -> std::io::Result<()> {
    let path = dir.join(CONTROL_FILE);
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(format!("{verb} {hex_id}\n").as_bytes())
}

/// Append a `"resync"` command to `<dir>/.riftpipe-control` so a running mesh peer
/// triggers an immediate paced full resend and digest check.
pub fn request_resync(dir: &Path) -> std::io::Result<()> {
    append(dir, "resync", "")
}

/// Request a running peer sharing `dir` as its state directory to shut down cleanly.
pub fn request_stop(dir: &Path) -> std::io::Result<()> {
    append(dir, "stop", "")
}

/// Tails the control file from its length at open (old lines ignored).
pub struct Control {
    path: PathBuf,
    offset: u64,
}

impl Control {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(CONTROL_FILE);
        let offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Control { path, offset }
    }

    /// New complete lines since last poll (malformed skipped); a trailing partial line
    /// waits; if the file shrank, restart from 0.
    pub fn poll(&mut self) -> Vec<Command> {
        let Ok(bytes) = std::fs::read(&self.path) else { return Vec::new() };
        if (bytes.len() as u64) < self.offset {
            self.offset = 0;
        }
        let tail = &bytes[self.offset as usize..];
        let Ok(text) = std::str::from_utf8(tail) else { return Vec::new() };
        let mut consumed = 0usize;
        let mut out = Vec::new();
        for line in text.split_inclusive('\n') {
            if !line.ends_with('\n') {
                // Trailing partial line: wait for the rest.
                break;
            }
            consumed += line.len();
            if let Some(cmd) = parse_line(line) {
                out.push(cmd);
            }
        }
        self.offset += consumed as u64;
        out
    }
}

// The join-request name rules live in core (the browser lib signs with them too).
pub use riftpipe_core::security::onboard::{clean_name, is_canonical_name, NAME_MAX_BYTES, NAME_MAX_CHARS};

/// Drop whitespace and `-` and lowercase — so a safety code or device id typed
/// by hand (with spaces, dashes, or mixed case) still compares equal.
pub fn normalize_code(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_lowercase()
}

/// Write `json` to `<dir>/.riftpipe-auth.json` atomically: write a sibling
/// `.tmp` file, then rename it over the real one.
pub fn write_state(dir: &Path, json: &str) -> std::io::Result<()> {
    let tmp = dir.join(format!("{STATE_FILE}.tmp"));
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, dir.join(STATE_FILE))
}

/// Read and parse `<dir>/.riftpipe-auth.json`; `None` on any I/O or parse error
/// (including "no such file" — there's no running restricted peer here).
pub fn read_state(dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join(STATE_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Delete `<dir>/.riftpipe-auth.json`, if present (clears a stale snapshot once
/// this device stops being restricted-and-unauthorized).
pub fn remove_state(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(STATE_FILE));
}

/// Seconds since the unix epoch (the clock `updatedAt` is stamped with).
pub fn unix_now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A warning when `dir`'s `state` is a dead peer's leftover: no peer holds `dir`'s lock
/// ([`peer_running`]). `None` while the peer runs.
pub fn stale_warning(dir: &Path, state: &serde_json::Value) -> Option<String> {
    if peer_running(dir) {
        return None;
    }
    let pid = state.get("pid").and_then(|v| v.as_u64()).map(|p| format!(" (pid {p})")).unwrap_or_default();
    Some(format!(
        "[riftpipe] warning: {STATE_FILE} was written by a peer{pid} that isn't running any more, so this \
         is out of date, and an `approve` queued now is only seen by a peer that is running on this dir"
    ))
}

/// The `(name, safety)` of the request from `device_hex` in `state["requests"]`, if any.
fn request_by_device(state: &serde_json::Value, device_hex: &str) -> Option<(String, String)> {
    state.get("requests")?.as_array()?.iter().find_map(|r| {
        if r.get("device")?.as_str()? == device_hex {
            Some((r.get("name")?.as_str()?.to_string(), r.get("safety")?.as_str()?.to_string()))
        } else {
            None
        }
    })
}

/// All `(device, name, safety)` in `state["requests"]` whose safety code normalizes to `code`.
fn requests_by_safety(state: &serde_json::Value, code: &str) -> Vec<(String, String, String)> {
    let Some(arr) = state.get("requests").and_then(|v| v.as_array()) else { return Vec::new() };
    arr.iter()
        .filter_map(|r| {
            let device = r.get("device")?.as_str()?.to_string();
            let name = r.get("name")?.as_str()?.to_string();
            let safety = r.get("safety")?.as_str()?.to_string();
            (normalize_code(&safety) == code).then_some((device, name, safety))
        })
        .collect()
}

/// Did the running peer drop a request because its list was full (`inboxOverflow`)?
pub fn inbox_overflowed(state: &serde_json::Value) -> bool {
    state.get("inboxOverflow").and_then(|v| v.as_bool()).unwrap_or(false)
}

fn label_for(name: &str, safety: &str) -> String {
    format!("{} (safety {safety})", serde_json::to_string(name).unwrap_or_default())
}

/// Resolve what `riftpipe approve <dir> <arg>` means: `arg` is either a 64-hex
/// device id, or an 8-hex safety code looked up against `state`'s pending
/// requests. Returns the device id, plus a human label when a matching
/// request's name/safety is known. Codes are refused once the peer's request
/// list overflowed ([`inbox_overflowed`]): a dropped request isn't listed, so a
/// listed one could have been ground to share its 32-bit code. A state whose
/// `role` isn't `"admin"` is refused outright: that peer can't approve.
pub fn resolve_approve_target(
    state: Option<&serde_json::Value>,
    arg: &str,
) -> Result<([u8; 32], Option<String>), String> {
    if let Some(role) = state.and_then(|s| s.get("role")) {
        if role.as_str() != Some("admin") {
            return Err("the peer running on this dir is not an Admin of the board, so it can't approve — \
                        run `riftpipe approve` on an Admin's dir"
                .to_string());
        }
    }
    let t = normalize_code(arg);
    if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        let id = hex32(&t).ok_or_else(|| "expected a 64-hex device id or an 8-hex safety code".to_string())?;
        let label = state.and_then(|s| request_by_device(s, &t)).map(|(name, safety)| label_for(&name, &safety));
        return Ok((id, label));
    }
    if t.len() == 8 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        let Some(state) = state else {
            return Err("no auth state file — is `riftpipe connect … --restricted` running on this dir?".to_string());
        };
        if inbox_overflowed(state) {
            return Err(format!(
                "the request list overflowed this session, so a dropped request could share safety code {t} \
                 with a listed one — confirm the device id out-of-band and approve by id (see `riftpipe requests <dir>`)"
            ));
        }
        let matches = requests_by_safety(state, &t);
        return match matches.len() {
            1 => {
                let (device, name, safety) = &matches[0];
                let id =
                    hex32(device).ok_or_else(|| "expected a 64-hex device id or an 8-hex safety code".to_string())?;
                Ok((id, Some(label_for(name, safety))))
            }
            0 => Err(format!("no pending request with safety code {t} — see `riftpipe requests <dir>`")),
            _ => Err(format!("safety code {t} matches several requests — approve by device id")),
        };
    }
    Err("expected a 64-hex device id or an 8-hex safety code".to_string())
}

/// Human lines for `riftpipe requests <dir>`: `"{safety}  {device}  {name}"`,
/// one per pending request. An empty name prints as `(no name)`.
pub fn format_requests(state: &serde_json::Value) -> Vec<String> {
    let Some(arr) = state.get("requests").and_then(|v| v.as_array()) else { return Vec::new() };
    arr.iter()
        .map(|r| {
            let device = r.get("device").and_then(|v| v.as_str()).unwrap_or_default();
            let safety = r.get("safety").and_then(|v| v.as_str()).unwrap_or_default();
            let name = r.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            let name = if name.is_empty() { "(no name)" } else { name };
            format!("{safety}  {device}  {name}")
        })
        .collect()
}

/// Human lines for `riftpipe members <dir>`: `"{device}  {role}"`, plus
/// `"  founder"` and/or `"  (this device)"` when those flags are set.
pub fn format_members(state: &serde_json::Value) -> Vec<String> {
    let Some(arr) = state.get("members").and_then(|v| v.as_array()) else { return Vec::new() };
    arr.iter()
        .map(|m| {
            let device = m.get("device").and_then(|v| v.as_str()).unwrap_or_default();
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or_default();
            let founder = m.get("founder").and_then(|v| v.as_bool()).unwrap_or(false);
            let me = m.get("me").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut line = format!("{device}  {role}");
            if founder {
                line.push_str("  founder");
            }
            if me {
                line.push_str("  (this device)");
            }
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_line_accepts_revoke_and_grant_rejects_garbage() {
        let id = "a".repeat(64);
        assert_eq!(parse_line(&format!("revoke {id}")), Some(Command::Revoke(hex32(&id).unwrap())));
        assert_eq!(parse_line(&format!("  grant {id}  ")), Some(Command::Grant(hex32(&id).unwrap())));
        assert_eq!(parse_line(&format!("approve {id}")), Some(Command::Approve(hex32(&id).unwrap())));
        assert_eq!(parse_line("revoke"), None);
        assert_eq!(parse_line("revoke nothex"), None);
        assert_eq!(parse_line(&format!("frobnicate {id}")), None);
        assert_eq!(parse_line(&format!("revoke {id} extra")), None);
        assert_eq!(parse_line(""), None);
    }

    #[test]
    fn parse_line_accepts_access_modes() {
        assert_eq!(parse_line("access viewer"), Some(Command::Access(AccessMode::LinkViewer)));
        assert_eq!(parse_line("  access restricted "), Some(Command::Access(AccessMode::Restricted)));
        assert_eq!(parse_line("access editor"), Some(Command::Access(AccessMode::LinkEditor)));
        assert_eq!(parse_line("access bogus"), None);
        assert_eq!(parse_line("access"), None);
        assert_eq!(parse_line("access viewer x"), None);
    }

    #[test]
    fn parse_line_accepts_delegate_claim_and_claim() {
        use riftpipe_core::security::identity::{ClaimDelegation, DeviceKey};
        let k = DeviceKey::from_seed(&[9u8; 32]);
        let d: ClaimDelegation = k.delegate_claim(&[1u8; 32], k.id(), [2u8; 16]);
        let tok = d.encode_token();
        assert_eq!(parse_line(&format!("delegate-claim {tok}")), Some(Command::DelegateClaim(d)));
        assert_eq!(parse_line("delegate-claim d1.bad"), None);
        assert_eq!(parse_line("delegate-claim"), None);
        assert_eq!(parse_line("claim"), Some(Command::Claim { force: false }));
        assert_eq!(parse_line("  claim-force  "), Some(Command::Claim { force: true }));
        assert_eq!(parse_line("claim extra"), None);
    }

    #[test]
    fn poll_only_sees_lines_appended_after_open_and_waits_for_newline() {
        let dir = std::env::temp_dir().join(format!("riftpipe-control-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let old_id = "b".repeat(64);
        append(&dir, "grant", &old_id).unwrap();

        let mut control = Control::open(&dir);
        assert_eq!(control.poll(), Vec::new());

        let revoke_id = "c".repeat(64);
        append(&dir, "revoke", &revoke_id).unwrap();
        // Write a partial line directly (no trailing newline).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(CONTROL_FILE))
                .unwrap();
            write!(f, "grant abc").unwrap();
        }
        assert_eq!(control.poll(), vec![Command::Revoke(hex32(&revoke_id).unwrap())]);

        // Complete the partial line with a valid id and a trailing newline.
        let grant_id = format!("abc{}", "d".repeat(61));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(CONTROL_FILE))
                .unwrap();
            writeln!(f, "{}", &grant_id[3..]).unwrap();
        }
        assert_eq!(control.poll(), vec![Command::Grant(hex32(&grant_id).unwrap())]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concurrent_appends_never_interleave_inside_a_line() {
        let dir = std::env::temp_dir().join(format!("riftpipe-control-race-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let threads: Vec<_> = (0..8u8)
            .map(|t| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let id = format!("{t:02x}").repeat(32);
                    for _ in 0..200 {
                        append(&dir, "grant", &id).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = std::fs::read_to_string(dir.join(CONTROL_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8 * 200);
        assert!(lines.iter().all(|l| parse_line(l).is_some()), "every line is whole");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalize_code_accepts_spaces_dashes_case() {
        assert_eq!(normalize_code("A1B2 C3D4"), "a1b2c3d4");
        assert_eq!(normalize_code("a1b2-c3d4"), "a1b2c3d4");
    }

    #[test]
    fn resolve_approve_target_by_code_or_id() {
        let device = "ab".repeat(32);
        let state = json!({"requests": [{"device": device, "name": "Bob", "safety": "a1b2 c3d4"}]});
        let want = hex32(&device).unwrap();

        assert_eq!(resolve_approve_target(Some(&state), "a1b2 c3d4").unwrap().0, want);
        assert_eq!(resolve_approve_target(Some(&state), "a1b2c3d4").unwrap().0, want);
        assert_eq!(resolve_approve_target(Some(&state), "A1B2 C3D4").unwrap().0, want);

        let err = resolve_approve_target(Some(&state), "deadbeef").unwrap_err();
        assert!(err.contains("no pending request"), "{err}");

        let all_c = "c".repeat(64);
        assert_eq!(resolve_approve_target(None, &all_c).unwrap().0, hex32(&all_c).unwrap());

        assert!(resolve_approve_target(Some(&state), "zz").is_err());

        let err = resolve_approve_target(None, "a1b2c3d4").unwrap_err();
        assert!(err.contains("no auth state"), "{err}");

        let two = json!({"requests": [
            {"device": "ab".repeat(32), "name": "Bob", "safety": "a1b2 c3d4"},
            {"device": "cd".repeat(32), "name": "Eve", "safety": "a1b2 c3d4"},
        ]});
        let err = resolve_approve_target(Some(&two), "a1b2c3d4").unwrap_err();
        assert!(err.contains("several"), "{err}");
    }

    #[test]
    fn resolve_approve_target_refuses_a_non_admin_peer() {
        let device = "ab".repeat(32);
        for role in [json!("member"), json!(null)] {
            let state = json!({"role": role,
                "requests": [{"device": device, "name": "Bob", "safety": "a1b2 c3d4"}]});
            for arg in ["a1b2c3d4", device.as_str()] {
                let err = resolve_approve_target(Some(&state), arg).unwrap_err();
                assert!(err.contains("not an Admin"), "{role} {arg}: {err}");
            }
        }
        let admin = json!({"role": "admin",
            "requests": [{"device": device, "name": "Bob", "safety": "a1b2 c3d4"}]});
        assert!(resolve_approve_target(Some(&admin), "a1b2c3d4").is_ok());
    }

    #[test]
    fn resolve_approve_target_refuses_codes_after_an_overflow() {
        let device = "ab".repeat(32);
        let state = json!({"inboxOverflow": true,
            "requests": [{"device": device, "name": "Bob", "safety": "a1b2 c3d4"}]});
        let err = resolve_approve_target(Some(&state), "a1b2 c3d4").unwrap_err();
        assert!(err.contains("overflowed") && err.contains("approve by id"), "{err}");
        assert_eq!(resolve_approve_target(Some(&state), &device).unwrap().0, hex32(&device).unwrap());
    }

    #[test]
    fn state_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("riftpipe-state-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();

        let json = json!({"version": 1, "requests": [], "members": []}).to_string();
        write_state(&dir, &json).unwrap();
        assert_eq!(read_state(&dir).unwrap(), serde_json::from_str::<serde_json::Value>(&json).unwrap());

        remove_state(&dir);
        assert_eq!(read_state(&dir), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A peer is running while it holds its lock, however old its state file; once the holder
    /// is gone (dropped here; killed in `tests/boards_cli.rs`) the state reads as stale.
    #[test]
    fn stale_warning_follows_the_peer_lock() {
        let dir = std::env::temp_dir().join(format!("riftpipe-peer-lock-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = json!({"pid": 4242, "updatedAt": 1});
        assert!(!peer_running(&dir), "no lock file: not running");
        assert!(stale_warning(&dir, &state).unwrap().contains("pid 4242"));
        let held = lock_peer(&dir).expect("free lock");
        assert!(peer_running(&dir));
        assert_eq!(stale_warning(&dir, &state), None, "an old updatedAt alone isn't stale");
        assert!(hold_lock(&dir.join(PEER_LOCK_FILE)).unwrap().is_none(), "a second holder is refused");
        drop(held);
        assert!(!peer_running(&dir));
        assert!(stale_warning(&dir, &state).is_some());
        assert!(lock_peer(&dir).is_some(), "free again");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A probe's shared lock held for a moment doesn't make the taker give up; a real holder does.
    #[test]
    fn hold_lock_retrying_waits_out_a_probe() {
        let dir = std::env::temp_dir().join(format!("riftpipe-lock-retry-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.lock");
        let probe = std::fs::File::create(&path).unwrap();
        probe.lock_shared().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(probe);
        });
        assert!(hold_lock(&path).unwrap().is_none(), "busy right now");
        let held = hold_lock_retrying(&path).unwrap().expect("taken once the probe let go");
        release.join().unwrap();
        assert!(hold_lock_retrying(&path).unwrap().is_none(), "a real holder: given up after a second");
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn format_lines() {
        let device = "ab".repeat(32);
        let state = json!({"requests": [{"device": device, "name": "Bob", "safety": "a1b2 c3d4"}]});
        assert_eq!(format_requests(&state), vec![format!("a1b2 c3d4  {device}  Bob")]);

        let noname = json!({"requests": [{"device": device, "name": "", "safety": "a1b2 c3d4"}]});
        assert_eq!(format_requests(&noname), vec![format!("a1b2 c3d4  {device}  (no name)")]);

        let id = "ff".repeat(32);
        let members = json!({"members": [{"device": id, "role": "admin", "founder": true, "me": true}]});
        assert_eq!(format_members(&members), vec![format!("{id}  admin  founder  (this device)")]);
    }

    #[test]
    fn stop_command_parses_and_roundtrips_through_control() {
        assert_eq!(parse_line("stop"), Some(Command::Stop));
        assert_eq!(parse_line("  stop \n"), Some(Command::Stop));
        assert_eq!(parse_line("stop extra"), None);

        let dir = std::env::temp_dir().join(format!(
            "riftpipe-control-stop-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut control = Control::open(&dir);
        assert_eq!(control.poll(), Vec::new());
        request_stop(&dir).unwrap();
        assert_eq!(control.poll(), vec![Command::Stop]);
        assert_eq!(control.poll(), Vec::new());
        std::fs::remove_dir_all(&dir).ok();
    }
}
