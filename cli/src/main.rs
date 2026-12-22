//! riftpipe CLI. `text` runs an offline demo of the CRDT core. `pipe share` and `pipe join`
//! do a real one-shot CRDT exchange over iroh; `connect` syncs a folder with a
//! browser peer over WebRTC; `serve` static-hosts a folder with live change
//! events; `signal` and `webrtc-echo` back the browser stack.

mod boards;
mod invite;
mod share;
mod telemetry;


use std::sync::Arc;

use riftpipe::file_types::text::EgWalkerText;
use riftpipe::net::negotiate::negotiate_link;
use riftpipe::security::secure::{authenticate, Ticket};
use riftpipe::net::transport::{accept_link, bind_accept, bind_connect, connect_link, local_addr};
use riftpipe::net::{anyerr, Counters};
use riftpipe::sync::folder::run_folder_reconnecting;
use riftpipe::sync::manifest::Manifest;
use riftpipe::sync::mirror::TextPeer;
use riftpipe::sync::pipe::{run_pipe_reconnecting, Role};
use riftpipe::sync::workspace::Workspace;

/// Parsed CLI options for `pipe share`/`pipe join`/`connect`.
#[derive(Clone, Default)]
struct Opts {
    pos: Vec<String>,
    pipe: bool,
    memory: bool,
    accept: bool,
    metrics: Option<String>,
    manifest: Option<String>,
    process: Option<String>,
    signal: Option<String>,
    /// Device-linking auth (mesh): sign our writes and reject unsigned/
    /// unauthorized ones. Identity persists in `<dir>/.device`.
    restricted: bool,
    /// Founder only: hex device ids to authorize (as Members) at startup.
    grant: Vec<String>,
    /// `--restricted` joiner only: display name on the broadcast join request.
    name: Option<String>,
    /// `connect --accept` only: forget `<dir>/.riftpipe-host` and mint a new
    /// identity + board secret (a new link), instead of resuming the old board.
    new_board: bool,
    /// `connect --accept` only: the general-access mode to set at startup (implies auth).
    access: Option<String>,
    /// `connect` only: `--discovery n0|dht|both` (see `net::rendezvous`).
    discovery: Option<String>,
    /// `connect` only: `--pkarr-relay <url>|none`, repeatable (board-record relays).
    pkarr_relays: Vec<String>,
    /// `connect` only: `--direct-dht` — also put/get the board record on the
    /// BitTorrent DHT directly (client-only node; off by default).
    direct_dht: bool,
    /// `pipe share` / `connect --accept` only: also print the ticket to stderr. Off by default: the
    /// ticket carries the board secret, and stderr ends up in logs (`<dir>.ticket` has it).
    print_ticket: bool,
    /// Optional external state directory (`--state-dir <path>`), separating riftpipe's
    /// machine-local state from the synced content directory/file.
    state_dir: Option<String>,
    /// Explicitly treat the target path as a single file (`--file`).
    file: bool,
    /// `connect` / `host`: repeatable glob patterns to include even if ignored (`--include <glob>`).
    include: Vec<String>,
    /// `connect` / `host`: repeatable glob patterns to exclude from sync (`--exclude <glob>`).
    exclude: Vec<String>,
    /// `connect` / `host`: disable built-in default ignore rules (`--no-default-ignore`, alias `--include-ignored`).
    no_default_ignore: bool,
    /// `connect <ticket> <dir>`: sync until verified convergence, then exit 0 (`--once`).
    once: bool,
}

/// Parse `args[2..]` into positionals + flags. `--metrics`/`--manifest`/
/// `--process`/`--signal` each take a value.
fn parse(args: &[String]) -> Opts {
    parse_slice(&args[2.min(args.len())..])
}

/// Parse a flag/positional slice (starting after the subcommand) into [`Opts`].
fn parse_slice(args: &[String]) -> Opts {
    let mut o = Opts {
        pos: Vec::new(),
        pipe: false,
        memory: false,
        accept: false,
        metrics: None,
        manifest: None,
        process: None,
        signal: None,
        restricted: false,
        grant: Vec::new(),
        name: None,
        new_board: false,
        access: None,
        discovery: None,
        pkarr_relays: Vec::new(),
        direct_dht: false,
        print_ticket: false,
        state_dir: None,
        file: false,
        include: Vec::new(),
        exclude: Vec::new(),
        no_default_ignore: false,
        once: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pipe" => o.pipe = true,
            "--memory" => o.memory = true,
            "--accept" => o.accept = true,
            "--restricted" => o.restricted = true,
            "--new-board" => o.new_board = true,
            "--direct-dht" => o.direct_dht = true,
            "--print-ticket" => o.print_ticket = true,
            "--file" => o.file = true,
            "--no-default-ignore" | "--include-ignored" => o.no_default_ignore = true,
            "--once" => o.once = true,
            "--include" => {
                if let Some(v) = args.get(i + 1).cloned() {
                    o.include.push(v);
                }
                i += 1;
            }
            "--exclude" => {
                if let Some(v) = args.get(i + 1).cloned() {
                    o.exclude.push(v);
                }
                i += 1;
            }
            "--state-dir" => {
                o.state_dir = args.get(i + 1).cloned();
                i += 1;
            }
            "--grant" => {
                if let Some(v) = args.get(i + 1).cloned() {
                    o.grant.push(v);
                }
                i += 1;
            }
            "--name" => {
                o.name = args.get(i + 1).cloned();
                i += 1;
            }
            "--access" => {
                o.access = args.get(i + 1).cloned();
                i += 1;
            }
            "--metrics" => {
                o.metrics = args.get(i + 1).cloned();
                i += 1;
            }
            "--manifest" => {
                o.manifest = args.get(i + 1).cloned();
                i += 1;
            }
            "--process" => {
                o.process = args.get(i + 1).cloned();
                i += 1;
            }
            "--signal" => {
                o.signal = args.get(i + 1).cloned();
                i += 1;
            }
            "--discovery" => {
                o.discovery = args.get(i + 1).cloned();
                i += 1;
            }
            "--pkarr-relay" => {
                if let Some(v) = args.get(i + 1).cloned() {
                    o.pkarr_relays.push(v);
                }
                i += 1;
            }
            s if s.starts_with("--") => {}
            s => o.pos.push(s.to_string()),
        }
        i += 1;
    }
    o
}

/// Load the manifest: `--manifest <path>` if given, else `<dir>/riftpipe.toml`,
/// else the default (all-rsync).
fn load_manifest(opts: &Opts, dir: &str) -> riftpipe::net::Result<Manifest> {
    let path = opts
        .manifest
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(dir).join("riftpipe.toml"));
    riftpipe::sync::manifest::load_or_default(&path).map_err(anyerr)
}

/// `connect`'s discovery settings from `--discovery` / `--pkarr-relay`.
fn discovery_config(opts: &Opts) -> Result<riftpipe::net::rendezvous::DiscoveryConfig, String> {
    use riftpipe_core::network::rendezvous::{parse_relays, DiscoveryMode};
    let v = opts.discovery.as_deref().unwrap_or("");
    let mode = DiscoveryMode::parse(v).ok_or_else(|| format!("unknown --discovery {v} (expected n0|dht|both)"))?;
    let pkarr_relays = if opts.pkarr_relays.is_empty() {
        None
    } else {
        parse_relays(&opts.pkarr_relays.join(",")).map_err(|p| format!("bad --pkarr-relay {p}"))?
    };
    if mode == DiscoveryMode::N0 && pkarr_relays.is_some() {
        eprintln!("[discovery] --pkarr-relay ignored with --discovery n0");
    }
    if !mode.uses_rendezvous() && opts.direct_dht {
        eprintln!("[discovery] --direct-dht ignored with --discovery n0");
    }
    let direct_dht = mode.uses_rendezvous() && opts.direct_dht;
    Ok(riftpipe::net::rendezvous::DiscoveryConfig { mode, pkarr_relays, direct_dht })
}

/// `riftpipe query <dir> <table> [--where field=value]... [--sort field] [--desc] [--limit n]`:
/// print the table's rows (`<dir>/<table dir>/<id>/row.toml`) as JSON lines, typed by the
/// `[[table]]` hints in `<dir>/riftpipe.toml`. Read-only. Parses `args[2..]` itself (`parse`
/// would take flag values as positionals).
fn query_cmd(args: &[String]) {
    use riftpipe::file_types::record::rows::{run_query, scan, Query};
    use riftpipe::sync::manifest::TableSpec;
    fn usage() -> ! {
        eprintln!("usage: riftpipe query <dir> <table> [--where field=value]... [--sort field] [--desc] [--limit n]");
        std::process::exit(2);
    }
    let mut pos: Vec<&str> = Vec::new();
    let mut q = Query::default();
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--where" => {
                let Some((k, v)) = it.next().and_then(|kv| kv.split_once('=')) else { usage() };
                q.filters.push((k.to_string(), v.to_string()));
            }
            "--sort" => q.sort = Some(it.next().cloned().unwrap_or_else(|| usage())),
            "--desc" => q.desc = true,
            "--limit" => q.limit = Some(it.next().and_then(|n| n.parse().ok()).unwrap_or_else(|| usage())),
            s if s.starts_with("--") => usage(),
            s => pos.push(s),
        }
    }
    let [dir, table] = pos.as_slice() else { usage() };
    if !riftpipe::file_types::record::rows::is_confined_dir(table) {
        eprintln!("[riftpipe] query: table {table:?} must be a relative name inside <dir> (not absolute, no '..' or leading '.')");
        std::process::exit(2);
    }
    let root = std::path::Path::new(dir);
    let manifest = riftpipe::sync::manifest::load_or_default(&root.join("riftpipe.toml")).unwrap_or_else(|e| {
        eprintln!("[riftpipe] query: {e}");
        std::process::exit(1);
    });
    let spec = manifest.table(table).cloned().unwrap_or_else(|| TableSpec::new(table));
    let rows = scan(root, &spec).unwrap_or_else(|e| {
        eprintln!("[riftpipe] query: {e}");
        std::process::exit(1);
    });
    for row in run_query(rows, &q) {
        println!("{}", serde_json::to_string(&row).expect("a row serializes"));
    }
}

/// Find `--flag value` in args, returning the value that follows the flag.
fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Where the in-memory `process` file goes: `--process <path>`, else `process`
/// when anything can be RAM-backed (`--memory`, or a manifest rule with
/// `backing = "memory"`), else none.
fn process_path(opts: &Opts, manifest: &Manifest) -> Option<String> {
    opts.process
        .clone()
        .or_else(|| (opts.memory || manifest.has_memory_rule()).then(|| "process".to_string()))
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str).unwrap_or("help") {
        "text" => demo_text(),
        // Print (creating if absent) the device id for `<dir>/.device` — so a
        // founder can `--grant` it. The seed stays local; only the public id prints.
        "device-id" => {
            match args.get(2) {
                Some(dir) => {
                    let _ = std::fs::create_dir_all(dir);
                    match riftpipe::sync::mesh::load_or_create_device(std::path::Path::new(dir)) {
                        Ok(key) => {
                            let id: String = key.id().iter().map(|b| format!("{b:02x}")).collect();
                            println!("{id}");
                        }
                        Err(e) => {
                            eprintln!("[riftpipe] device-id: {dir}/.device: {e}");
                            std::process::exit(1);
                        }
                    }
                }
                None => eprintln!("usage: riftpipe device-id <dir>"),
            }
        }
        // Live admin commands on a running `connect … --restricted` peer: queue a
        // revoke/grant by appending to <dir>/.riftpipe-control, which the running
        // mesh loop polls once a second (`riftpipe::sync::control`).
        "revoke" | "grant" => {
            let verb = args[1].clone();
            let (state_dir, pos) = split_state_dir_flag(&args[2..]);
            let parsed = match (state_dir, pos.as_slice()) {
                (Some(sd), [id]) if hex_to_32(id).is_some() => Some((sd, *id)),
                (Some(sd), [_, id]) if hex_to_32(id).is_some() => Some((sd, *id)),
                (None, [dir, id]) if hex_to_32(id).is_some() => Some((riftpipe::boards::list::resolve_dir(dir), *id)),
                _ => None,
            };
            match parsed {
                Some((path, id)) => {
                    match riftpipe::sync::control::append(&path, &verb, id) {
                        Ok(()) => println!("queued `{verb} {id}` for the running restricted peer on {}", path.display()),
                        Err(e) => eprintln!("[riftpipe] {verb} failed: {e}"),
                    }
                }
                None => eprintln!("usage: riftpipe {verb} [<dir|board>] <device-id> [--state-dir <path>]   # applied by the running `connect … --restricted` admin peer"),
            }
        }
        "resync" => {
            match args.get(2) {
                Some(dir) if !dir.starts_with('-') && args.len() == 3 => {
                    let path = riftpipe::boards::list::resolve_dir(dir);
                    match riftpipe::sync::control::request_resync(&path) {
                        Ok(()) => println!("queued `resync` for the running peer on {}", path.display()),
                        Err(e) => {
                            eprintln!("[riftpipe] resync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
                _ => {
                    eprintln!("usage: riftpipe resync <dir|board>");
                    std::process::exit(2);
                }
            }
        }
        "delegate-claim" => {
            let mut force = false;
            let mut pos = Vec::new();
            for a in &args[2..] {
                if a == "--force" {
                    force = true;
                } else if a.starts_with('-') {
                    eprintln!("[riftpipe] delegate-claim: unknown flag {a}");
                    std::process::exit(2);
                } else {
                    pos.push(a.as_str());
                }
            }
            let [dir, id] = pos.as_slice() else {
                eprintln!("usage: riftpipe delegate-claim <dir|board> <device-id> [--force]");
                std::process::exit(2);
            };
            let Some(target) = hex_to_32(id) else {
                eprintln!("[riftpipe] delegate-claim: invalid device-id (expected 64 hex chars)");
                std::process::exit(2);
            };
            let path = riftpipe::boards::list::resolve_dir(dir);
            match riftpipe::sync::mesh::delegate_claim_dir(&path, target, force) {
                Ok(token) => println!("{token}"),
                Err(e) => {
                    eprintln!("[riftpipe] delegate-claim: {e}");
                    std::process::exit(1);
                }
            }
        }
        "claim" => {
            let mut force = false;
            let mut pos = Vec::new();
            for a in &args[2..] {
                if a == "--force" {
                    force = true;
                } else if a.starts_with('-') {
                    eprintln!("[riftpipe] claim: unknown flag {a}");
                    std::process::exit(2);
                } else {
                    pos.push(a.as_str());
                }
            }
            let [dir] = pos.as_slice() else {
                eprintln!("usage: riftpipe claim <dir|board> [--force]");
                std::process::exit(2);
            };
            let path = riftpipe::boards::list::resolve_dir(dir);
            match riftpipe::sync::mesh::claim_dir(&path, force) {
                Ok(true) => println!("queued claim for the running peer on {}", path.display()),
                Ok(false) => println!("claimed board in {}", path.display()),
                Err(e) => {
                    eprintln!("[riftpipe] claim: {e}");
                    std::process::exit(1);
                }
            }
        }
        // Read-only views of a running restricted peer's auth state, written to
        // <dir>/.riftpipe-auth.json by the mesh loop (`riftpipe::sync::control`).
        "requests" | "members" => {
            let verb = args[1].as_str();
            let (state_dir, raw_pos) = split_state_dir_flag(&args[2..]);
            let json = raw_pos.contains(&"--json");
            let pos: Vec<&str> = raw_pos.into_iter().filter(|a| *a != "--json").collect();
            let path = match (state_dir, pos.first()) {
                (Some(sd), _) => sd,
                (None, Some(dir)) => riftpipe::boards::list::resolve_dir(dir),
                (None, None) => {
                    eprintln!("usage: riftpipe requests|members <dir|board> [--state-dir <path>] [--json]");
                    std::process::exit(2);
                }
            };
            let Some(state) = riftpipe::sync::control::read_state(&path) else {
                eprintln!("[riftpipe] no auth state in {} — run `riftpipe connect … --restricted` on it first", path.display());
                std::process::exit(1);
            };
            if let Some(w) = riftpipe::sync::control::stale_warning(&path, &state) {
                eprintln!("{w}");
            }
            if json {
                println!("{}", state.get(verb).cloned().unwrap_or(serde_json::json!([])));
            } else if verb == "requests" {
                let lines = riftpipe::sync::control::format_requests(&state);
                if lines.is_empty() {
                    eprintln!("no pending requests");
                }
                if riftpipe::sync::control::inbox_overflowed(&state) {
                    eprintln!(
                        "[riftpipe] warning: the request list overflowed this session — some requests were dropped; \
                         approve by device id, not safety code"
                    );
                }
                for line in lines {
                    println!("{line}");
                }
            } else {
                for line in riftpipe::sync::control::format_members(&state) {
                    println!("{line}");
                }
            }
        }
        // The general-access dial of a running Admin peer: print it, or queue a change
        // through the same control file `grant`/`revoke` use.
        "access" => {
            let (state_dir, pos) = split_state_dir_flag(&args[2..]);
            let (path, mode_arg) = match (state_dir, pos.as_slice()) {
                (Some(sd), []) => (sd, None),
                (Some(sd), [m]) if riftpipe_core::security::epoch::AccessMode::parse(m).is_some() => (sd, Some(*m)),
                (Some(sd), [_dir]) => (sd, None),
                (Some(sd), [_dir, m]) => (sd, Some(*m)),
                (None, [dir]) => (riftpipe::boards::list::resolve_dir(dir), None),
                (None, [dir, m]) => (riftpipe::boards::list::resolve_dir(dir), Some(*m)),
                _ => {
                    eprintln!("usage: riftpipe access [<dir|board>] [restricted|viewer|editor] [--state-dir <path>]");
                    std::process::exit(2);
                }
            };
            match mode_arg {
                None => match riftpipe::sync::control::read_state(&path) {
                    Some(s) => {
                        if let Some(w) = riftpipe::sync::control::stale_warning(&path, &s) {
                            eprintln!("{w}");
                        }
                        println!("{}", s.get("access").and_then(|v| v.as_str()).unwrap_or("unknown"));
                    }
                    None => {
                        eprintln!(
                            "[riftpipe] no auth state in {} — no peer with a device identity is running on it. A plain link-holder \
                             (`connect <link> <dir>` without --restricted) follows the board's setting and logs `[access] board access is now …`; \
                             the host runs `riftpipe connect --accept … --restricted|--access <mode>`",
                            path.display()
                        );
                        std::process::exit(1);
                    }
                },
                Some(m) if riftpipe_core::security::epoch::AccessMode::parse(m).is_some() => {
                    let state = riftpipe::sync::control::read_state(&path);
                    if state.as_ref().and_then(|s| s.get("role")).and_then(|r| r.as_str()) != Some("admin") {
                        eprintln!("[riftpipe] warning: the peer on {} isn't a running Admin — it will ignore this", path.display());
                    }
                    match riftpipe::sync::control::append(&path, "access", m) {
                        Ok(()) => println!("queued `access {m}` for the running peer on {}", path.display()),
                        Err(e) => {
                            eprintln!("[riftpipe] access failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
                Some(m) => {
                    eprintln!("[riftpipe] access: expected restricted, viewer or editor (got {m:?})");
                    std::process::exit(2);
                }
            }
        }
        // Resolve a device id or safety code against the running peer's auth
        // state, then queue it through the same control file `grant`/`revoke` use.
        "approve" => {
            let (state_dir, pos) = split_state_dir_flag(&args[2..]);
            let (path, target) = match (state_dir, pos.as_slice()) {
                (Some(sd), [t, rest @ ..]) if !rest.is_empty() || riftpipe::sync::control::resolve_approve_target(None, t).is_ok() || hex_to_32(t).is_some() => {
                    if rest.is_empty() {
                        (sd, (*t).to_string())
                    } else if hex_to_32(t).is_some() || t.chars().all(|c| c.is_ascii_digit() || c == '-') {
                        let mut combined = (*t).to_string();
                        for r in rest {
                            combined.push_str(r);
                        }
                        (sd, combined)
                    } else {
                        (sd, rest.concat())
                    }
                }
                (Some(sd), [t]) => (sd, (*t).to_string()),
                (None, [dir, rest @ ..]) if !rest.is_empty() => {
                    (riftpipe::boards::list::resolve_dir(dir), rest.concat())
                }
                _ => {
                    eprintln!("usage: riftpipe approve [<dir|board>] <device-id|safety-code> [--state-dir <path>]");
                    std::process::exit(2);
                }
            };
            let state = riftpipe::sync::control::read_state(&path);
            if let Some(w) = state.as_ref().and_then(|s| riftpipe::sync::control::stale_warning(&path, s)) {
                eprintln!("{w}");
            }
            match riftpipe::sync::control::resolve_approve_target(state.as_ref(), &target) {
                Ok((id, label)) => {
                    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
                    match riftpipe::sync::control::append(&path, "approve", &hex) {
                        Ok(()) => {
                            let suffix = label.map(|l| format!(" {l}")).unwrap_or_default();
                            println!(
                                "queued `approve` for device {hex}{suffix} — the running restricted admin peer on {} grants it and wraps the read key",
                                path.display()
                            );
                        }
                        Err(e) => {
                            eprintln!("[riftpipe] approve failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
                Err(m) => {
                    eprintln!("[riftpipe] approve: {m}");
                    std::process::exit(1);
                }
            }
        }
        "share" => std::process::exit(share::cmd_share(&args[2..]).await),
        "join" => std::process::exit(share::cmd_join(&args[2..]).await),
        "shares" => std::process::exit(share::cmd_shares(&args[2..]).await),
        "peers" => std::process::exit(share::cmd_peers(&args[2..]).await),
        "pipe" => std::process::exit(cmd_pipe(&args[2..]).await),
        "host" => {
            let mut opts = parse(&args);
            opts.accept = true;
            let discovery = match discovery_config(&opts) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[riftpipe] {e}");
                    std::process::exit(2);
                }
            };
            if opts.once {
                eprintln!("[riftpipe] --once is only supported when joining a board: riftpipe connect <ticket> <dir> --once");
                std::process::exit(2);
            }
            let res = match opts.pos.first() {
                Some(path) => connect_accept(path, &opts, discovery, None, None).await,
                None => {
                    eprintln!("usage: riftpipe host <file|dir> [--state-dir <path>] [--file] [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--new-board] [--restricted | --access <restricted|viewer|editor>] [--discovery n0|dht|both] [--pkarr-relay <url>|none]... [--print-ticket]");
                    return;
                }
            };
            if let Err(e) = res {
                eprintln!("[riftpipe] host failed: {e}");
                std::process::exit(1);
            }
        }
        "connect" => {
            let opts = parse(&args);
            let discovery = match discovery_config(&opts) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[riftpipe] {e}");
                    std::process::exit(2);
                }
            };
            if let Err(msg) = validate_connect_opts(&opts) {
                eprintln!("[riftpipe] {msg}");
                std::process::exit(2);
            }
            let res = if opts.accept {
                match opts.pos.first() {
                    Some(dir) => connect_accept(dir, &opts, discovery, None, None).await,
                    None => {
                        eprintln!("usage: riftpipe connect --accept <dir> [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--new-board] [--metrics <path>] [--discovery n0|dht|both] [--pkarr-relay <url>|none]... [--print-ticket]");
                        return;
                    }
                }
            } else {
                match (opts.pos.first(), opts.pos.get(1)) {
                    (Some(target), Some(dir)) => connect_dial(target, dir, &opts, discovery, None, None).await,
                    _ => {
                        eprintln!("usage: riftpipe connect <ticket|browser-link|connection-id> <dir> [--once] [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--signal ws://…] [--metrics <path>] [--discovery n0|dht|both] [--pkarr-relay <url>|none]...");
                        eprintln!("       riftpipe connect --accept <dir> [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--new-board] [--metrics <path>] [--discovery n0|dht|both] [--pkarr-relay <url>|none]...");
                        return;
                    }
                }
            };
            if let Err(e) = res {
                eprintln!("[riftpipe] connect failed: {e}");
                std::process::exit(1);
            }
        }
        "serve" => {
            let dir = args.get(2).cloned().unwrap_or_default();
            let port = flag_value(&args, "--port").and_then(|v| v.parse().ok()).unwrap_or(8080);
            if dir.is_empty() {
                eprintln!("usage: riftpipe serve <dir> [--port 8080]");
            } else {
                // The HTTP server is synchronous (tiny_http); run it off the async
                // runtime so a future sync task can share the process.
                let res = tokio::task::spawn_blocking(move || serve_dir(&dir, port)).await;
                if let Ok(Err(e)) = res {
                    eprintln!("[serve] failed: {e}");
                }
            }
        }
        "signal" => {
            let port = flag_value(&args, "--port").and_then(|v| v.parse().ok()).unwrap_or(9000);
            if let Err(e) = riftpipe::app::signal::serve(port).await {
                eprintln!("[signal] serve failed: {e}");
            }
        }
        "pkarr-relay" => {
            use riftpipe::net::pkarr_relay::LocalPkarrRelay;
            let port = flag_value(&args, "--port").and_then(|v| v.parse().ok()).unwrap_or(0u16);
            let bind = flag_value(&args, "--bind").unwrap_or_else(|| "127.0.0.1".into());
            let addr = format!("{bind}:{port}");
            if !riftpipe::net::pkarr_relay::is_loopback_bind(&addr) {
                eprintln!(
                    "[pkarr-relay] warning: binding {addr} beyond loopback — this is an in-memory test/self-hosting \
                     relay (no auth, no persistence; anyone who can reach it can store up to {} records and \
                     sees the IPs of peers that use it)",
                    riftpipe::net::pkarr_relay::MAX_ENTRIES
                );
            }
            match LocalPkarrRelay::spawn(&addr) {
                Ok(r) => {
                    println!("{}", r.url());
                    eprintln!("[pkarr-relay] listening on {} (in-memory, no DHT) — ^C to stop", r.url());
                    let _ = tokio::signal::ctrl_c().await;
                }
                Err(e) => {
                    eprintln!("[pkarr-relay] failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        // Cross-stack bridge probe: connect to a browser peer via the signaling
        // server, send a message, print the one received. Used by the e2e test.
        "webrtc-echo" => {
            use riftpipe::net::Link;
            let room = args.get(2).cloned().unwrap_or_default();
            let signal = flag_value(&args, "--signal").unwrap_or_else(|| "ws://127.0.0.1:9000".to_string());
            let send = flag_value(&args, "--send").unwrap_or_else(|| "hello-from-native".to_string());
            match riftpipe::net::webrtc::connect_via_signaling(&signal, &room).await {
                Ok(mut link) => {
                    let _ = link.send(send.into_bytes()).await;
                    match link.recv().await {
                        Ok(Some(b)) => println!("GOT:{}", String::from_utf8_lossy(&b)),
                        _ => eprintln!("webrtc-echo: no message"),
                    }
                    // Stay open briefly so our sent message reaches the peer before
                    // we close (otherwise the faster side races the slower's recv).
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Err(e) => eprintln!("webrtc-echo: connect failed: {e}"),
            }
        }
        "query" => query_cmd(&args),
        "boards" if args.get(2).map(String::as_str) == Some("run") => boards_run(&args).await,
        "boards" if args.get(2).map(String::as_str) == Some("telemetry") => {
            std::process::exit(boards::run_telemetry(&args).await)
        }
        "boards" => std::process::exit(boards::run(&args)),
        "invite" => std::process::exit(invite::run(&args).await),
        "telemetry" => std::process::exit(telemetry::run(&args).await),
        "server" => cmd_server(&args).await,
        _ => {
            eprintln!("riftpipe — collaborative pipe");
            eprintln!("usage:");
            eprintln!("  riftpipe text                # eg-walker convergence demo (offline)");
            eprintln!("  riftpipe share <file|dir> [--mode rw|ro|drop] [--ttl 72h] [--uses 1] [--auto-approve] [--format text|md|json] [--name <label>] [--service]");
            eprintln!("                                      # share a file or folder via an expiring invite link (inv1.…); prints invite to stdout");
            eprintln!("  riftpipe join <inv1...> [dest] [--once] [--timeout 120s] [--file] [--name <label>] [--service]");
            eprintln!("                                      # join a shared file or folder from an invite link (continuous or --once)");
            eprintln!("  riftpipe shares <list|status|stop>  # inspect or stop registered shares on this device");
            eprintln!("  riftpipe peers <list|revoke>        # inspect or revoke authorized peers on a share");
            eprintln!("  riftpipe invite <add|list|revoke|create|serve|join>  # manage expiring invite links (inv1.…)");
            eprintln!("  riftpipe pipe share <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>] [--print-ticket]");
            eprintln!("                                      # writes the ticket to <file|dir>.ticket; --print-ticket also prints it (it holds the secret: keep it out of logs)");
            eprintln!("  riftpipe pipe join <ticket> <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>]");
            eprintln!("  riftpipe connect <ticket|browser-link|connection-id> <dir> [--once] [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--signal ws://127.0.0.1:9000] [--metrics <path>] [--discovery n0|dht|both] [--pkarr-relay <url>|none]...");
            eprintln!("                                      # tree-sync a dir with a peer. a mesh ticket (from `connect --accept`, or a");
            eprintln!("                                      # browser share link's hex ticket after '#') joins that folder's iroh-gossip");
            eprintln!("                                      # mesh natively — same protocol browsers speak, no signaling server. anything");
            eprintln!("                                      # else is a signaling connection-id — WebRTC via --signal (byte totals on exit)");
            eprintln!("                                      # --once: sync until verified convergence (including large files), then exit 0");
            eprintln!("                                      # --include <glob> / --exclude <glob>: repeatable filter rules (last match wins)");
            eprintln!("                                      # --no-default-ignore (alias --include-ignored): disable built-in ignore list");
            eprintln!("                                      # --restricted [--name <text>]: joins a restricted board and asks for access");
            eprintln!("                                      # automatically — a signed request carrying <text> + a safety code to compare out-of-band");
            eprintln!("  riftpipe connect --accept <dir> [--include <glob>]... [--exclude <glob>]... [--no-default-ignore] [--new-board] [--restricted | --access <restricted|viewer|editor>] [--grant <device-id>]... [--discovery n0|dht|both] [--pkarr-relay <url>|none]... [--print-ticket]");
            eprintln!("                                      # host a gossip-mesh swarm for <dir>: writes a mesh ticket to <dir>.ticket that a browser OR CLI");
            eprintln!("                                      # peer joins with `connect <ticket> <dir>` — one protocol, N peers, no signaling.");
            eprintln!("                                      # --print-ticket: also print the ticket (it holds the board secret — logs keep it)");
            eprintln!("                                      # <dir> is the same board across restarts (identity persists in <dir>/.riftpipe-host)");
            eprintln!("                                      # --new-board: forget <dir>/.riftpipe-host and mint a new board/link");
            eprintln!("                                      #   a --restricted host also resumes its trust log + epochs (<dir>/.riftpipe-sync/<board>/auth.state)");
            eprintln!("                                      # --restricted: only devices the founder grants can READ or write — content is sealed under a rotating epoch key");
            eprintln!("                                      # --access viewer: anyone with the link can VIEW; only granted/approved devices edit (editor: anyone edits; restricted = --restricted)");
            eprintln!("                                      #   --access sets a board with no stored setting; after that `riftpipe access <dir> <mode>` changes it");
            eprintln!("                                      # --grant <id> authorizes a device at startup (get one via `device-id <dir>`)");
            eprintln!("                                      # --discovery dht: find peers via a sealed board record on pkarr relays / BitTorrent DHT — nothing published to n0 DNS (relays still carry traffic)");
            eprintln!("                                      #   (default n0; both = n0 DNS + the board record); --pkarr-relay <url> replaces the default relays, `none` = no relays");
            eprintln!("                                      #   --direct-dht: also use the BitTorrent DHT directly (off by default). It binds a random UDP");
            eprintln!("                                      #   port, contacts the public bootstrap hosts (router.bittorrent.com, dht.transmissionbt.com,");
            eprintln!("                                      #   dht.libtorrent.org, relay.pkarr.org) and runs client-only: it answers/stores nothing for others");
            eprintln!("  riftpipe device-id <dir>            # print (creating if absent) this device's id for <dir> — share it to be --grant'ed");
            eprintln!("  riftpipe revoke <dir> <device-id>    # remove a device from a running restricted board (rotates the read key)");
            eprintln!("  riftpipe grant <dir> <device-id>     # authorize a device on a running restricted board");
            eprintln!("  riftpipe resync <dir|board>          # queue a manual resync on a running peer");
            eprintln!("  riftpipe requests <dir> [--json]     # list a running restricted board's pending join requests");
            eprintln!("  riftpipe approve <dir> <device-id|safety-code>  # grant a pending join request, by id or safety code");
            eprintln!("  riftpipe members <dir> [--json]      # list a running restricted board's authorized devices");
            eprintln!("  riftpipe access <dir> [restricted|viewer|editor]  # show or change a running board's general access (Admin; restricted rotates the read key)");
            eprintln!("  riftpipe delegate-claim <dir> <device-id> [--force]  # issue a one-time creator delegation token (d1.…) for a peer to claim the board");
            eprintln!("  riftpipe claim <dir> [--force]      # claim a creator-bound board as its creator (--force cancels an unused delegation)");
            eprintln!("  riftpipe serve <dir> [--port 8080]  # static-host a folder + SSE change events at /events");
            eprintln!("                                      # (pipe share/join a folder + serve = live-updating static site)");
            eprintln!("  riftpipe signal [--port 9000]       # WebRTC signaling relay for browser peers");
            eprintln!("  riftpipe pkarr-relay [--port 0] [--bind 127.0.0.1]   # tiny in-memory pkarr relay (tests / self-hosted board discovery)");
            eprintln!("                                      # env RIFTPIPE_IROH_RELAY=<url>, RIFTPIPE_IROH_PKARR=<url>: every endpoint uses that iroh relay / that pkarr relay instead of n0's relays / n0's DNS");
            eprintln!("  riftpipe webrtc-echo <connection-id> [--signal ws://…] [--send <msg>]  # cross-stack bridge probe");
            eprintln!("  riftpipe query <dir> <table> [--where f=v]... [--sort f] [--desc] [--limit n]   # rows (<table>/<id>/row.toml) as JSON lines");
            eprintln!("  riftpipe boards <list|host|join|remove|link|run|status|reset-auth-mark|delegate-claim|claim>   # manage this device's board list and sync");
            eprintln!("  riftpipe invite <add|create|list|revoke|serve|join>   # create, list, revoke, serve, or join expiring invite links (inv1.…)");
            eprintln!("  riftpipe telemetry collector <init|run|status>  # initialize, run, or inspect a Restricted telemetry collector");
            eprintln!("  riftpipe server [--always-on]       # run the on-demand (or --always-on) board server");
            eprintln!("\nedit the file in your $EDITOR; changes converge across peers.");
            eprintln!("a DIR syncs the whole folder: each file gets the algorithm riftpipe.toml assigns");
            eprintln!("(text-crdt / rsync-file / wal-db / lww-record / image — PNG tile merge). See DESIGN.md §17.");
            eprintln!("--pipe     speak the editor edit-stream protocol on stdin/stdout (for bridges)");
            eprintln!("--memory   hold resources in RAM (no disk mirror); see them in the --process file.");
            eprintln!("           a rule's `backing = \"memory\"|\"file\"` in riftpipe.toml overrides this per glob");
            eprintln!("--manifest path to riftpipe.toml (default: <dir>/riftpipe.toml)");
            eprintln!("--process  write size+hash of all in-memory resources to <path> (default: process, with --memory or a backing = \"memory\" rule)");
            eprintln!("--metrics  write a one-line status to <path> for tmux to display");
            eprintln!("try ./run-local.sh for a two-peer tmux demo.");
        }
    }
}

fn print_pipe_usage() {
    eprintln!("usage:");
    eprintln!("  riftpipe pipe share <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>] [--print-ticket]");
    eprintln!("  riftpipe pipe join <ticket> <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>]");
}

async fn cmd_pipe(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("share") => {
            let opts = parse_slice(&args[1..]);
            match opts.pos.first().cloned() {
                Some(file) => {
                    if let Err(e) = share(&file, &opts).await {
                        eprintln!("[riftpipe] pipe share failed: {e}");
                        return 1;
                    }
                    0
                }
                None => {
                    eprintln!("usage: riftpipe pipe share <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>] [--print-ticket]");
                    2
                }
            }
        }
        Some("join") => {
            let opts = parse_slice(&args[1..]);
            match (opts.pos.first().cloned(), opts.pos.get(1).cloned()) {
                (Some(ticket), Some(file)) => {
                    if let Err(e) = join(&ticket, &file, &opts).await {
                        eprintln!("[riftpipe] pipe join failed: {e}");
                        return 1;
                    }
                    0
                }
                _ => {
                    eprintln!("usage: riftpipe pipe join <ticket> <file|dir> [--pipe] [--memory] [--metrics <path>] [--manifest <path>] [--process <path>]");
                    2
                }
            }
        }
        Some("-h" | "--help") => {
            print_pipe_usage();
            0
        }
        None => {
            print_pipe_usage();
            2
        }
        Some(other) => {
            eprintln!("unknown pipe subcommand: {other}");
            print_pipe_usage();
            2
        }
    }
}


async fn cmd_server(args: &[String]) {
    match args.get(2).map(String::as_str) {
        Some("add") => {
            let dir = match args.get(3) {
                Some(d) if !d.starts_with('-') => std::path::PathBuf::from(d),
                _ => {
                    eprintln!("usage: riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>");
                    std::process::exit(2);
                }
            };
            let Some(url) = flag_value(args, "--url") else {
                eprintln!("missing required --url <WAKE_URL>");
                eprintln!("usage: riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>");
                std::process::exit(2);
            };
            let Some(token) = flag_value(args, "--token") else {
                eprintln!("missing required --token <ADMIN_TOKEN>");
                eprintln!("usage: riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>");
                std::process::exit(2);
            };
            let allow_dev = riftpipe::sync::wake_client::allow_dev_urls_from_env();
            match riftpipe::sync::wake_client::server_add_board(&dir, &url, &token, allow_dev).await {
                Ok(res) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "wakeUrl": res.wake_url,
                            "headBaseUrl": res.head_base_url,
                            "deviceId": res.device_id_hex,
                            "topic": res.topic,
                            "headId": res.head_id,
                            "head": res.head_hex,
                            "saved": res.saved,
                        })
                    );
                }
                Err(e) => {
                    eprintln!("[server] add failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("remove") => {
            let dir = match args.get(3) {
                Some(d) if !d.starts_with('-') => std::path::PathBuf::from(d),
                _ => {
                    eprintln!("usage: riftpipe server remove <dir> [--token <ADMIN_TOKEN>]");
                    std::process::exit(2);
                }
            };
            let token = flag_value(args, "--token");
            let allow_dev = riftpipe::sync::wake_client::allow_dev_urls_from_env();
            match riftpipe::sync::wake_client::server_remove_board(&dir, token.as_deref(), allow_dev).await {
                Ok(url) => {
                    println!("{}", serde_json::json!({ "removed": true, "wakeUrl": url }));
                }
                Err(e) => {
                    eprintln!("[server] remove failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some("status") => {
            let dir = match args.get(3) {
                Some(d) if !d.starts_with('-') => std::path::PathBuf::from(d),
                _ => {
                    eprintln!("usage: riftpipe server status <dir>");
                    std::process::exit(2);
                }
            };
            let allow_dev = riftpipe::sync::wake_client::allow_dev_urls_from_env();
            match riftpipe::sync::wake_client::server_status_board(&dir, allow_dev).await {
                Ok(rep) => {
                    let state = match rep.head_check {
                        riftpipe_core::sync::head::HeadCheck::UpToDate { .. } => "up_to_date",
                        riftpipe_core::sync::head::HeadCheck::NeedsWake => "needs_wake",
                        riftpipe_core::sync::head::HeadCheck::PendingNoChange => "pending_no_change",
                        riftpipe_core::sync::head::HeadCheck::Unavailable => "unavailable",
                    };
                    println!(
                        "{}",
                        serde_json::json!({
                            "configured": rep.configured,
                            "wakeUrl": rep.wake_url,
                            "headBaseUrl": rep.head_base_url,
                            "deviceId": rep.device_id_hex,
                            "state": state,
                            "lastSyncedMs": rep.last_synced_ms,
                        })
                    );
                }
                Err(e) => {
                    eprintln!("[server] status failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        _ => {}
    }

    let mut always_on = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--always-on" => always_on = true,
            "--help" | "-h" => {
                println!("usage: riftpipe server [--always-on]");
                println!("       riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>");
                println!("       riftpipe server remove <dir> [--token <ADMIN_TOKEN>]");
                println!("       riftpipe server status <dir>");
                println!();
                println!("Run or manage the on-demand (or --always-on) encrypted board server.");
                println!();
                println!("Options:");
                println!("  --always-on   Keep relay-only sessions open for all enrolled boards");
                println!("                and flush dirty state after quiet intervals and on shutdown");
                println!("  -h, --help    Print this help message");
                println!();
                println!("Required environment (server daemon):");
                println!("  ADMIN_TOKEN          Admin bearer token (>= 32 bytes)");
                println!("  SERVER_STORAGE_KEY   64-hex (32-byte) key for encrypted storage");
                println!("  DATA_DIR or S3_*     Local directory or S3-compatible object storage");
                return;
            }
            other => {
                eprintln!("unknown argument for `riftpipe server`: {other}");
                eprintln!("usage: riftpipe server [--always-on]");
                eprintln!("       riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>");
                eprintln!("       riftpipe server remove <dir> [--token <ADMIN_TOKEN>]");
                eprintln!("       riftpipe server status <dir>");
                std::process::exit(2);
            }
        }
    }
    if let Err(e) = riftpipe::server::run_server(always_on).await {
        eprintln!("[server] {e}");
        std::process::exit(1);
    }
}

/// Serve a file for live collaboration: go online (so the ticket is dialable from
/// anywhere via relay), write the secret-bearing ticket to `<file>.ticket` (printed
/// only with `--print-ticket`), accept + authenticate one peer, then run.
async fn share(file: &str, opts: &Opts) -> riftpipe::net::Result<()> {
    use std::time::Duration;
    let endpoint = bind_accept().await?;
    // Best-effort: get a relay home so peers on other networks can reach us.
    // Falls back to direct addresses (LAN/loopback) if there's no internet.
    let _ = tokio::time::timeout(Duration::from_secs(5), endpoint.online()).await;
    let addr = local_addr(&endpoint).await;

    let ticket = Ticket::new(addr);
    let secret = ticket.secret;
    let encoded = ticket.encode();
    let sidecar = write_ticket_sidecar(std::path::Path::new(file), &encoded);
    announce_ticket(&encoded, &sidecar, opts.print_ticket, "share this ticket with a peer");
    eprintln!("waiting for a peer to join...");

    // A directory -> folder mode: multiplex every resource over one link, each on
    // the algorithm the manifest assigns (DESIGN.md §17). Reconnects on drop.
    if std::path::Path::new(file).is_dir() {
        let counters = Arc::new(Counters::default());
        let manifest = load_manifest(opts, file)?;
        let process = process_path(opts, &manifest);
        let ws = Workspace::new(file, manifest, opts.memory).map_err(anyerr)?;
        let m = opts.metrics.clone().map(|p| (p, basename(file).to_string()));
        eprintln!("authenticated — live syncing folder {file} (end-to-end encrypted). ^C to stop.");
        return run_folder_reconnecting(
            endpoint, Role::Accept, secret, counters, ws, m, process,
        )
        .await;
    }

    // --pipe gets reconnection (persistent doc, re-dials on drop); file-mirror is
    // single-shot.
    if opts.pipe {
        let counters = Arc::new(Counters::default());
        let m = opts.metrics.clone().map(|p| (p, basename(file).to_string()));
        return run_pipe_reconnecting(endpoint, Role::Accept, secret, counters, m).await;
    }
    let mut link = accept_link(&endpoint).await?;
    authenticate(&mut link, &secret).await?;
    let peer = link.remote_id();
    // `nl` (and its iroh keepalive on a WebRTC upgrade) lives for the whole loop.
    let mut nl = negotiate_link(link).await;
    if let Some(path) = opts.metrics.clone() {
        riftpipe::monitor::metrics::spawn(endpoint.clone(), peer, nl.counters.clone(), path, basename(file).into());
    }
    eprintln!("authenticated — live syncing {file} ({:?}, end-to-end encrypted). ^C to stop.", nl.transport);
    live_file_loop(file, &mut *nl.link).await
}

/// Join a shared file/dir via its ticket: dial, authenticate with the secret, run.
async fn join(ticket: &str, file: &str, opts: &Opts) -> riftpipe::net::Result<()> {
    let ticket = Ticket::decode(ticket)?;
    let endpoint = bind_connect().await?;

    // A directory -> folder mode (see `share`). The joiner discovers the
    // sharer's files as their frames arrive.
    if std::path::Path::new(file).is_dir() {
        let counters = Arc::new(Counters::default());
        let manifest = load_manifest(opts, file)?;
        let process = process_path(opts, &manifest);
        let ws = Workspace::new(file, manifest, opts.memory).map_err(anyerr)?;
        let m = opts.metrics.clone().map(|p| (p, basename(file).to_string()));
        return run_folder_reconnecting(
            endpoint, Role::Connect(ticket.addr), ticket.secret, counters, ws, m, process,
        )
        .await;
    }

    if opts.pipe {
        let counters = Arc::new(Counters::default());
        let m = opts.metrics.clone().map(|p| (p, basename(file).to_string()));
        return run_pipe_reconnecting(endpoint, Role::Connect(ticket.addr), ticket.secret, counters, m).await;
    }
    let mut link = connect_link(&endpoint, ticket.addr).await?;
    authenticate(&mut link, &ticket.secret).await?;
    let peer = link.remote_id();
    // `nl` (and its iroh keepalive on a WebRTC upgrade) lives for the whole loop.
    let mut nl = negotiate_link(link).await;
    if let Some(path) = opts.metrics.clone() {
        riftpipe::monitor::metrics::spawn(endpoint.clone(), peer, nl.counters.clone(), path, basename(file).into());
    }
    eprintln!("authenticated — live syncing {file} ({:?}, end-to-end encrypted). ^C to stop.", nl.transport);
    live_file_loop(file, &mut *nl.link).await
}

/// `riftpipe connect <target> <dir>`: tree-sync `dir` with a peer. `<target>`
/// resolves in order:
///
/// 1. a browser share **link** (anything with `#`) → the fragment after the
///    LAST `#` is the ticket, resolved by the rules below;
/// 2. a mesh ticket — hex(postcard(EndpointAddr)), what `connect --accept` prints
///    and a browser peer's share link carries → join its iroh-gossip mesh (same
///    topic + wire frames browsers and CLI hosts speak; no signaling server);
/// 3. anything else → a signaling connection-id (WebRTC via `--signal`).
async fn connect_dial(
    target: &str,
    dir: &str,
    opts: &Opts,
    discovery: riftpipe::net::rendezvous::DiscoveryConfig,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    telemetry_tx: Option<tokio::sync::watch::Sender<riftpipe_core::sync::telemetry::SyncTelemetrySnapshot>>,
) -> riftpipe::net::Result<()> {
    // A share link carries the ticket in its URL fragment (after the LAST '#').
    let target = target.rsplit('#').next().unwrap_or(target);
    if let Some(decoded) = riftpipe::sync::mesh::decode_ticket(target) {
        // Browser mesh path: join the board's sealed gossip swarm as a native
        // peer. The ticket's BoardSecret derives the topic + frame cipher.
        let layout = resolve_cli_layout(dir, opts)?;
        let content_root = layout.content_root().to_path_buf();
        let state_dir = layout.state_dir().to_path_buf();
        let path_filter = build_path_filter(&content_root, opts);
        let (watcher, rx) = riftpipe::sync::tree::watch_target_filtered(layout.target(), path_filter.clone());
        let mut peer = riftpipe::sync::tree::TreePeer::new();
        peer.set_path_filter(path_filter.clone());
        if layout.is_external() || matches!(layout.target(), riftpipe::sync::layout::ContentTarget::File(_)) {
            peer.set_layout(layout.clone());
        }
        peer.lock_mesh_tree(&content_root)?;
        let binding = riftpipe_core::security::identity::BoardBinding::from_secret(&decoded.board);
        apply_auth(&mut peer, &state_dir, opts, AuthRole::Joiner, binding)?;
        eprintln!(
            "[riftpipe] joining sealed board {} (host {}); syncing {}",
            riftpipe::sync::mesh::board_fingerprint(&decoded.board),
            decoded.addr.id,
            content_root.display()
        );
        let (confirm_tx, mut confirm_rx) = riftpipe::sync::mesh::confirm_channel();
        let (progress_tx, progress_rx) = riftpipe::sync::mesh::progress_channel();
        let mut reporter_rx = progress_rx.clone();
        let reporter_task = tokio::spawn(async move {
            let mut last_line: Option<String> = None;
            loop {
                let snap = reporter_rx.borrow_and_update().clone();
                if let Some(line) = format_progress_line(&snap) {
                    if last_line.as_deref() != Some(line.as_str()) {
                        eprintln!("{line}");
                        last_line = Some(line);
                    }
                }
                if reporter_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        let mut run_opts = riftpipe::sync::mesh::RunOpts::new()
            .with_watch(rx)
            .with_poll(watcher.is_none())
            .with_path_filter(path_filter)
            .with_confirm(confirm_tx)
            .with_progress(progress_tx);
        if layout.is_external() {
            run_opts = run_opts.with_state_dir(state_dir);
        }
        if let Some(tx) = telemetry_tx {
            run_opts = run_opts.with_telemetry(tx);
        }
        let allow_dev = riftpipe::sync::wake_client::allow_dev_urls_from_env();
        if let Some(hint) = decoded.server_hint(allow_dev) {
            run_opts = run_opts.with_server_hint(hint).with_fresh_invite(true);
        }
        let once_handle = if opts.once {
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let effective_shutdown = match shutdown {
                Some(ext_stop) => {
                    let (merged_tx, merged_rx) = tokio::sync::oneshot::channel();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = ext_stop => {}
                            _ = stop_rx => {}
                        }
                        let _ = merged_tx.send(());
                    });
                    merged_rx
                }
                None => stop_rx,
            };
            run_opts = run_opts.with_shutdown(effective_shutdown);
            let mut once_progress_rx = progress_rx;
            Some(tokio::spawn(async move {
                let res = riftpipe::sync::wait_converged(
                    &mut confirm_rx,
                    &mut once_progress_rx,
                    riftpipe::sync::ConvergeOpts::default(),
                )
                .await;
                match &res {
                    Ok(final_snap) => {
                        eprintln!(
                            "[riftpipe] converged — ↑{} files ({}B) ↓{} files ({}B), exiting (--once)",
                            final_snap.files_sent,
                            final_snap.bytes_sent,
                            final_snap.files_received,
                            final_snap.bytes_received,
                        );
                    }
                    Err(e) => {
                        eprintln!("[riftpipe] --once failed: {e}");
                    }
                }
                let _ = stop_tx.send(());
                res
            }))
        } else {
            if let Some(stop) = shutdown {
                run_opts = run_opts.with_shutdown(stop);
            }
            None
        };
        let run_res = riftpipe::sync::mesh::join_and_run_with_opts(
            decoded.board,
            decoded.addr,
            discovery,
            &content_root,
            &mut peer,
            run_opts,
        )
        .await;
        reporter_task.abort();
        if let Some(handle) = once_handle {
            let once_res = handle.await;
            run_res?;
            match once_res {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(e)) => return Err(anyerr(e)),
                Err(e) => return Err(anyerr(e)),
            }
        }
        return run_res;
    }
    if riftpipe_core::security::ticket::is_prefixed_link(target) {
        return Err(riftpipe::net::anyerr("invalid or unsupported board ticket (t2./inv1.)"));
    }
    // Connection-id path (WebRTC via signaling). There's no iroh Endpoint here,
    // so the tmux metrics side-car (which needs one for `connection_kind`)
    // can't run — the session's byte totals are reported when it ends instead.
    let signal = opts
        .signal
        .clone()
        .unwrap_or_else(|| "ws://127.0.0.1:9000".to_string());
    let counters = Arc::new(Counters::default());
    let res = match shutdown {
        Some(stop) => tokio::select! {
            r = riftpipe::sync::tree::connect(&signal, target, dir, counters.clone()) => r,
            _ = stop => Ok(()),
        },
        None => riftpipe::sync::tree::connect(&signal, target, dir, counters.clone()).await,
    };
    eprintln!(
        "[riftpipe] session ended — ↑{}B ↓{}B",
        counters.sent.load(std::sync::atomic::Ordering::Relaxed),
        counters.recv.load(std::sync::atomic::Ordering::Relaxed),
    );
    res
}

/// Parse 64 hex chars into a 32-byte array (a device id or a seed).
fn hex_to_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Which side configures auth: the board's host (founder) or a joiner.
#[derive(Clone, Copy)]
enum AuthRole {
    /// `connect --accept`; `resuming` = an existing `<dir>/.riftpipe-host` is resumed.
    Host { resuming: bool },
    /// `connect <ticket> <dir>`.
    Joiner,
}

/// Configure device-linking auth on a mesh `TreePeer` bound to `board` when
/// `--restricted` or `--access <mode>` is set: load/persist this device's identity, turn on signing +
/// enforcement, and restore the board's persisted trust log + epoch announces
/// (`<dir>/.riftpipe-sync/<board>/auth.state`). A host then checks it may resume
/// (`mesh::check_restricted_resume`), self-signs the genesis, and grants each
/// `--grant <hex>` device id as a Member unless the log already knows it, and moves
/// the general-access dial to `--access <mode>` if it differs. Prints
/// this device's id (share it to be granted). No-op otherwise.
fn apply_auth(
    peer: &mut riftpipe::sync::tree::TreePeer,
    dir: &std::path::Path,
    opts: &Opts,
    role: AuthRole,
    binding: riftpipe_core::security::identity::BoardBinding,
) -> riftpipe::net::Result<()> {
    use riftpipe::sync::tree::{AuthRestore, StartupGrant};
    peer.set_board(binding);
    peer.lock_recovery_namespace(dir)?;
    let access = match opts.access.as_deref() {
        None => None,
        Some(s) => Some(
            riftpipe_core::security::epoch::AccessMode::parse(s)
                .ok_or_else(|| anyerr(format!("--access must be restricted, viewer or editor (got {s:?})")))?,
        ),
    };
    if !opts.restricted && access.is_none() {
        if opts.name.is_some() {
            eprintln!("[auth] --name only applies with --restricted (ignored)");
        }
        if matches!(role, AuthRole::Host { .. }) && binding.creator.is_some() {
            let key = riftpipe::sync::mesh::load_or_create_device(dir)
                .map_err(|e| anyerr(format!("{}/.device: {e}", dir.display())))?;
            peer.set_identity(key, false);
            let _ = peer.restore_auth(dir);
        }
        return Ok(());
    }
    let key = riftpipe::sync::mesh::load_or_create_device(dir).map_err(|e| anyerr(format!("{}/.device: {e}", dir.display())))?;
    let id_hex: String = key.id().iter().map(|b| format!("{b:02x}")).collect();
    peer.set_identity(key, true);
    let genesis = peer.make_genesis(None).ok_or_else(|| anyerr("missing identity or board binding"))?;
    let restore = peer.restore_auth(dir);
    if access.is_some() && matches!(role, AuthRole::Joiner) {
        eprintln!("[auth] --access only applies to the host (connect --accept); a joiner follows the board's setting — an Admin changes it with `riftpipe access <dir> <mode>`");
    }
    match (&restore, role) {
        (AuthRestore::Restored { trust, epochs }, _) => {
            eprintln!("[auth] restored {trust} trust entries and {epochs} epoch announces for this board")
        }
        (AuthRestore::Rejected(why), AuthRole::Joiner) => {
            eprintln!("[auth] ignoring the persisted trust log/epochs ({why}) — relearning them from the board")
        }
        _ => {}
    }
    if let AuthRole::Host { resuming } = role {
        let mark = riftpipe::sync::mesh::read_auth_mark(dir);
        riftpipe::sync::mesh::check_restricted_resume(dir, resuming, &restore, peer.founder(), peer.device_id(), mark)?;
        peer.track_auth_mark();
    }
    peer.recover_auth(dir)?;
    if let AuthRole::Host { .. } = role {
        peer.add_trust(genesis);
        for g in &opts.grant {
            let Some(gid) = hex_to_32(g) else {
                eprintln!("[auth] ignoring malformed --grant {g}");
                continue;
            };
            match peer.grant_at_startup(gid) {
                StartupGrant::Granted => eprintln!("[auth] granted device {g} (Member)"),
                StartupGrant::AlreadyAuthorized => {
                    eprintln!("[auth] --grant {g} skipped: already authorized on this board")
                }
                StartupGrant::Revoked => eprintln!(
                    "[auth] --grant {g} skipped: this device was revoked on this board — re-authorize it on the running board with: riftpipe grant {} {g}",
                    dir.display()
                ),
                StartupGrant::NoIdentity => {}
            }
        }
        if let Some(mode) = access {
            if let riftpipe::sync::tree::StartupAccess::Kept(stored) = peer.access_at_startup(mode, dir) {
                eprintln!(
                    "[access] --access {} ignored: this board's stored setting is {} (it was changed on the running board) — change it with: riftpipe access {} {}",
                    mode.as_str(),
                    stored.as_str(),
                    dir.display(),
                    mode.as_str()
                );
            }
        }
        // Persist the genesis + grants now, not first in the mesh loop: a first run
        // that dies while going online must still be resumable (its .riftpipe-host
        // already exists). Epoch 1 is minted and saved by the loop's startup.
        peer.save_auth(dir);
    }
    if let Some(n) = &opts.name {
        peer.set_request_name(n);
    }
    eprintln!("[auth] restricted mode — this device id: {id_hex}");
    eprintln!("[access] general access: {} ({})", peer.mode().as_str(), peer.mode().describe());
    if matches!(role, AuthRole::Joiner) {
        if let Some(req) = peer.my_request() {
            let name_json = serde_json::to_string(&req.name).unwrap_or_default();
            let safety = req.safety_code();
            let safety_nospace = safety.replace(' ', "");
            eprintln!(
                "[auth] join request name={name_json} safety={safety} — the board owner approves it with: riftpipe approve <their-dir> {safety_nospace}"
            );
        }
    }
    Ok(())
}

/// `riftpipe connect --accept <dir>`: the hosting side of tree sync — it
/// **hosts a gossip-mesh swarm** for `dir` and writes a mesh ticket to the
/// `<dir>.ticket` sidecar (printed only with `--print-ticket`: it holds the board secret). This is the exact protocol a browser host
/// speaks, so browsers and CLI peers join with the same `connect <ticket>` —
/// one mesh, no signaling, no native-only transport. Edits on any peer
/// converge. `_opts` (e.g. `--metrics`) is unused: the metrics side-car reports
/// a single link's `connection_kind`, which a swarm doesn't have. The same
/// `dir` is the same board across restarts (identity + board secret persist
/// in `<dir>/.riftpipe-host`); `--new-board` mints a new one. A `--restricted`
/// host also resumes its trust log + epochs from
/// `<dir>/.riftpipe-sync/<board>/auth.state`.
async fn connect_accept(
    dir: &str,
    opts: &Opts,
    discovery: riftpipe::net::rendezvous::DiscoveryConfig,
    mut shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    telemetry_tx: Option<tokio::sync::watch::Sender<riftpipe_core::sync::telemetry::SyncTelemetrySnapshot>>,
) -> riftpipe::net::Result<()> {
    use riftpipe::sync::{mesh, tree};
    use std::time::Duration;

    let layout = resolve_cli_layout(dir, opts)?;
    let content_root = layout.content_root().to_path_buf();
    let state_dir = layout.state_dir().to_path_buf();
    let path_filter = build_path_filter(&content_root, opts);
    let mut peer = tree::TreePeer::new();
    peer.set_path_filter(path_filter.clone());
    if layout.is_external() || matches!(layout.target(), riftpipe::sync::layout::ContentTarget::File(_)) {
        peer.set_layout(layout.clone());
    }
    peer.lock_mesh_tree(&content_root)?;
    // Host role: load (or mint) a persisted identity + board secret, so a
    // restart resumes the SAME board (same topic, same EndpointId) instead of
    // a different one.
    let resuming = mesh::host_resumes(&state_dir, opts.new_board);
    let host = mesh::load_or_create_host(&state_dir, opts.new_board)?;
    let binding = riftpipe_core::security::identity::BoardBinding::from_secret(&host.board);
    apply_auth(&mut peer, &state_dir, opts, AuthRole::Host { resuming }, binding)?; // founder: genesis + any --grant ids
    let (watcher, rx) = tree::watch_target_filtered(layout.target(), path_filter.clone());

    // Go online (best-effort relay home) so the ticket dials cross-network.
    let Some(session) = (match shutdown.as_mut() {
        Some(stop) => tokio::select! {
            r = mesh::open_host(&state_dir, host, discovery, Duration::from_secs(5)) => Some(r?),
            _ = stop => None,
        },
        None => Some(mesh::open_host(&state_dir, host, discovery, Duration::from_secs(5)).await?),
    }) else {
        return Ok(());
    };
    let sidecar = write_ticket_sidecar(&state_dir, &session.ticket);
    announce_ticket(
        &session.ticket,
        &sidecar,
        opts.print_ticket,
        "share this ticket — a browser or CLI joins the same sealed board with `connect`",
    );
    let host_file_name = if session.host.version == 2 { mesh::HOST_FILE_V2 } else { mesh::HOST_FILE };
    eprintln!(
        "[mesh] host id {} (board {}) — identity + board secret persist in {}/{} (restart = same board; --new-board mints a new link)",
        session.conn.endpoint().id(),
        mesh::board_fingerprint(&session.host.board),
        state_dir.display(),
        host_file_name
    );
    eprintln!("hosting {} on the gossip mesh (sealed); waiting for peers...", dir);

    let mut run_opts = mesh::RunOpts::new()
        .with_watch(rx)
        .with_poll(watcher.is_none())
        .with_path_filter(path_filter);
    if layout.is_external() {
        run_opts = run_opts.with_state_dir(state_dir);
    }
    if let Some(stop) = shutdown {
        run_opts = run_opts.with_shutdown(stop);
    }
    if let Some(tx) = telemetry_tx {
        run_opts = run_opts.with_telemetry(tx);
    }
    mesh::run_with(session.conn, &content_root, &mut peer, run_opts).await
}

/// Extract `--state-dir <path>` from a slice of CLI arguments, returning the optional state dir
/// and all remaining arguments in order.
fn split_state_dir_flag(args: &[String]) -> (Option<std::path::PathBuf>, Vec<&str>) {
    let mut state_dir = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--state-dir" {
            if let Some(v) = args.get(i + 1) {
                state_dir = Some(std::path::PathBuf::from(v));
                i += 2;
                continue;
            }
        }
        rest.push(args[i].as_str());
        i += 1;
    }
    (state_dir, rest)
}

/// Resolve a CLI `<file|dir>` + optional `--state-dir` / `--file` into a prepared [`StateLayout`].
fn resolve_cli_layout(raw_path: &str, opts: &Opts) -> riftpipe::net::Result<riftpipe::sync::layout::StateLayout> {
    use riftpipe::sync::layout::{ContentTarget, StateLayout};
    let p = std::path::Path::new(raw_path);
    let is_file = opts.file || p.is_file();
    if is_file {
        let target = ContentTarget::File(p.to_path_buf()).validate_and_prepare()?;
        let state_dir = match opts.state_dir.as_deref() {
            Some(sd) => std::path::PathBuf::from(sd),
            None => StateLayout::default_state_dir(&StateLayout::derive_share_id(&target)).map_err(anyerr)?,
        };
        let layout = StateLayout::external(target, state_dir);
        layout.ensure_state_dir().map_err(anyerr)?;
        Ok(layout)
    } else if let Some(sd) = opts.state_dir.as_deref() {
        let target = ContentTarget::Dir(p.to_path_buf()).validate_and_prepare()?;
        let layout = StateLayout::external(target, sd);
        layout.ensure_state_dir().map_err(anyerr)?;
        Ok(layout)
    } else {
        let canon = riftpipe::sync::tree::prepare_dir(p)?;
        Ok(StateLayout::in_tree(canon))
    }
}

/// The `<dir>.ticket` sidecar for scripts: owner-only, sealed when `dir` holds the
/// `secrets::MARKER_FILE` (a board `riftpipe boards` manages). Best effort: the path if written.
fn write_ticket_sidecar(dir: &std::path::Path, ticket: &str) -> Option<std::path::PathBuf> {
    use riftpipe::security::secrets::{is_sealed_dir, write_secret_file};
    let path = std::path::PathBuf::from(format!("{}.ticket", dir.display()));
    match write_secret_file(&path, ticket.as_bytes(), is_sealed_dir(dir)) {
        Ok(()) => Some(path),
        Err(e) => {
            eprintln!("[riftpipe] couldn't write the ticket sidecar {}: {e}", path.display());
            None
        }
    }
}

/// Tell the user where the ticket is without logging it: the ticket holds the board secret,
/// and a host's stderr is a log (a pod log, a launchd/systemd journal). `--print-ticket`
/// (`print`) prints it after `headline` as before; else only where to get it.
fn announce_ticket(ticket: &str, sidecar: &Option<std::path::PathBuf>, print: bool, headline: &str) {
    if print {
        eprintln!("{headline}:\n\n{ticket}\n");
        return;
    }
    match sidecar {
        Some(path) => eprintln!(
            "the ticket (it holds the board secret) is in {} — or `riftpipe boards link <slug>` for a managed board; --print-ticket prints it here",
            path.display()
        ),
        None => eprintln!("the ticket (it holds the board secret) isn't printed — rerun with --print-ticket to print it here"),
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn entry_without_name(
    e: &riftpipe::boards::list::BoardEntry,
) -> riftpipe::boards::list::BoardEntry {
    let mut c = e.clone();
    c.name = None;
    c
}

/// Before `boards run` starts a board: seal its dir, seed a missing host board.md, and open the
/// link. `list_seal_error` = why the list's plaintext links couldn't be sealed; a board still
/// holding one isn't started. Returns the plaintext link (a join) or None (a host);
/// Err = why the board isn't started (no secret in it).
fn prepare_managed_board(
    entry: &riftpipe::boards::list::BoardEntry,
    list_seal_error: Option<&str>,
) -> Result<Option<String>, String> {
    use riftpipe::security::secrets::{seal_dir, unseal, SEALED_PREFIX};
    std::fs::create_dir_all(&entry.dir)
        .and_then(|()| seal_dir(&entry.dir))
        .map_err(|e| format!("sealing its secrets in {}: {e}", entry.dir.display()))?;
    if entry.role == riftpipe::boards::list::Role::Host {
        use riftpipe::boards::meta::{read_name, write_board_md_if_absent};
        let name = read_name(&entry.dir);
        let name = name.as_deref().or(entry.name.as_deref()).unwrap_or(&entry.slug);
        write_board_md_if_absent(&entry.dir, name)
            .map_err(|e| format!("seeding {}: {e}", entry.dir.join("board.md").display()))?;
    }
    let Some(link) = entry.link.as_deref() else {
        return Ok(None);
    };
    if let Some(why) = list_seal_error.filter(|_| !link.starts_with(SEALED_PREFIX)) {
        return Err(format!("its link is still in plaintext and couldn't be sealed: {why}"));
    }
    let plain = unseal(link).map_err(|e| format!("its link: {e}"))?;
    String::from_utf8(plain).map(Some).map_err(|_| "its link isn't text".to_string())
}

async fn boards_run(args: &[String]) {
    use riftpipe::boards::list::{config_dir, list_path, seal_list_links, BoardList};
    use riftpipe::boards::run::{write_run_status, BoardRunState, RunStatus, RUN_LOCK_FILE, RUN_STATUS_FILE};
    use riftpipe::security::secrets::SEALED_PREFIX;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    let opts = parse(args);
    if let Err(e) = discovery_config(&opts) {
        eprintln!("[riftpipe] {e}");
        std::process::exit(2);
    }

    let status_path = config_dir().join(RUN_STATUS_FILE);
    if let Some(parent) = status_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    // Held for the whole run (the kernel drops it however we exit): one `boards run` per config
    // dir, and `boards status` reads a live run from it — no heartbeat rewrites. Retried for a
    // second: `boards alive` and riftboard probe it.
    let _run_lock = match riftpipe::sync::control::hold_lock_retrying(&config_dir().join(RUN_LOCK_FILE)) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            let pid = std::fs::read_to_string(&status_path)
                .ok()
                .and_then(|t| serde_json::from_str::<RunStatus>(&t).ok())
                .map(|s| format!(" (pid {})", s.pid))
                .unwrap_or_default();
            eprintln!("riftpipe boards run is already running{pid}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("[boards] can't lock {}: {e}", config_dir().join(RUN_LOCK_FILE).display());
            std::process::exit(1);
        }
    };
    let mut last_status = Vec::new();

    let status = Arc::new(Mutex::new(RunStatus::default()));
    let mut running: HashMap<String, RunningBoard> = HashMap::new();
    // Threads of boards stopped because the list changed, until they end.
    let mut stopping: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut warned_empty = false;
    // Boards that couldn't be prepared, with the reason last printed (printed once per reason).
    let mut failed: HashMap<String, String> = HashMap::new();

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");

    loop {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tick.tick() => {}
                _ = tokio::signal::ctrl_c() => break,
                _ = sigterm.recv() => break,
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = tick.tick() => {}
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        stopping.retain(|t| !t.is_finished());

        let lp = list_path();
        match BoardList::load(&lp) {
            Ok(mut list) => {
                // A join from before sealing holds its link in plaintext: seal it in the list
                // first. If that fails, those boards don't start (below).
                let mut list_seal_error = None;
                if list.boards.iter().any(|b| b.link.as_deref().is_some_and(|l| !l.starts_with(SEALED_PREFIX))) {
                    match seal_list_links(&lp) {
                        Ok(sealed) => list = sealed,
                        Err(e) => list_seal_error = Some(e.to_string()),
                    }
                }

                let to_stop: Vec<String> = running
                    .iter()
                    .filter(|(slug, cur)| match list.get(slug) {
                        Some(next) => entry_without_name(next) != entry_without_name(&cur.entry),
                        None => true,
                    })
                    .map(|(slug, _)| slug.clone())
                    .collect();
                for slug in to_stop {
                    if let Some(board) = running.remove(&slug) {
                        let _ = board.stop.send(());
                        stopping.push(board.thread);
                    }
                    status.lock().unwrap().boards.remove(&slug);
                }
                failed.retain(|slug, _| {
                    let keep = list.get(slug).is_some();
                    if !keep {
                        status.lock().unwrap().boards.remove(slug);
                    }
                    keep
                });

                if list.boards.is_empty() {
                    if !warned_empty {
                        eprintln!(
                            "[boards] no boards on this device's list ({}) — riftpipe boards host|join",
                            lp.display()
                        );
                        warned_empty = true;
                    }
                } else {
                    warned_empty = false;
                }

                for entry in list.boards {
                    if running.contains_key(&entry.slug) {
                        continue;
                    }
                    let slug = entry.slug.clone();
                    // The board's secrets sealed, its link opened: else it isn't started.
                    let link = match prepare_managed_board(&entry, list_seal_error.as_deref()) {
                        Ok(link) => link,
                        Err(why) => {
                            if failed.get(&slug) != Some(&why) {
                                eprintln!("[boards] {slug}: not started — {why}");
                            }
                            status.lock().unwrap().boards.insert(
                                slug.clone(),
                                BoardRunState { state: "retrying".to_string(), since: unix_now_secs(), error: Some(why.clone()) },
                            );
                            failed.insert(slug, why);
                            continue;
                        }
                    };
                    failed.remove(&slug);
                    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
                    let mut thread_entry = entry.clone();
                    thread_entry.link = link;
                    let thread_opts = opts.clone();
                    let thread_status = Arc::clone(&status);
                    match std::thread::Builder::new()
                        .name(format!("board-{slug}"))
                        .spawn(move || {
                            board_thread(thread_entry, thread_opts, stop_rx, thread_status)
                        }) {
                        Ok(thread) => {
                            running.insert(slug, RunningBoard { entry, stop: stop_tx, thread });
                        }
                        Err(e) => {
                            eprintln!("[boards] {slug}: failed to spawn thread: {e}");
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "[boards] can't read {}: {e} — keeping the boards running",
                    lp.display()
                );
            }
        }

        // Only when a board's state changed: an idle run writes nothing. A failed write is
        // retried on the next tick.
        let _ = write_run_status(&status_path, &mut status.lock().unwrap(), &mut last_status, unix_now_secs());
    }
    // Ctrl-C or SIGTERM.
    stop_boards(running, stopping).await;
    let _ = std::fs::remove_file(&status_path);
    std::process::exit(0);
}

/// A board `boards run` started: its list entry, the sender that stops its session, its thread.
struct RunningBoard {
    entry: riftpipe::boards::list::BoardEntry,
    stop: tokio::sync::oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

/// How long `boards run`, on Ctrl-C or SIGTERM, waits for its boards' sessions to end.
const BOARDS_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// `boards run` got Ctrl-C or SIGTERM: stop every board and wait (up to [`BOARDS_STOP_WAIT`]) for
/// their threads (`threads`: those already told to stop), so each session writes "stopped" to its
/// `.riftpipe-sync.json` while it still holds its peer lock.
async fn stop_boards(
    running: std::collections::HashMap<String, RunningBoard>,
    mut threads: Vec<std::thread::JoinHandle<()>>,
) {
    for board in running.into_values() {
        let _ = board.stop.send(());
        threads.push(board.thread);
    }
    let deadline = tokio::time::Instant::now() + BOARDS_STOP_WAIT;
    while threads.iter().any(|t| !t.is_finished()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

type BoardTelemetryHandles = (
    Option<tokio::sync::watch::Sender<riftpipe_core::sync::telemetry::SyncTelemetrySnapshot>>,
    Option<tokio::sync::oneshot::Sender<()>>,
    Option<tokio::task::JoinHandle<()>>,
);

fn spawn_board_telemetry(
    entry: &riftpipe::boards::list::BoardEntry,
    discovery: riftpipe::net::rendezvous::DiscoveryConfig,
) -> BoardTelemetryHandles {
    use riftpipe::sync::mesh;
    use riftpipe::sync::telemetry_producer::{
        load_telemetry_ticket, TelemetryProducer, TelemetryProducerConfig, TelemetryStopReason,
    };

    let telemetry_ticket = match load_telemetry_ticket(&entry.dir) {
        Ok(Some(t)) => t,
        Ok(None) => {
            eprintln!(
                "[telemetry] {}: telemetry enabled in boards.toml, but no sealed telemetry ticket is stored — run `riftpipe boards telemetry enable {}`",
                entry.slug, entry.slug
            );
            return (None, None, None);
        }
        Err(e) => {
            eprintln!(
                "[telemetry] {}: failed to read sealed telemetry ticket: {e}",
                entry.slug
            );
            return (None, None, None);
        }
    };

    let board_binding = match boards::resolve_board_binding(entry) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[telemetry] {}: {e}", entry.slug);
            return (None, None, None);
        }
    };

    let device_key = match mesh::load_or_create_device(&entry.dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[telemetry] {}: could not load device key: {e}", entry.slug);
            return (None, None, None);
        }
    };

    let mut cfg = TelemetryProducerConfig::new(
        entry.dir.clone(),
        board_binding,
        device_key,
        telemetry_ticket,
        discovery,
    );
    cfg.cap_bytes = entry.effective_telemetry_cap_bytes();

    let (tx, rx) = mesh::telemetry_channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let slug = entry.slug.clone();
    let handle = tokio::spawn(async move {
        match TelemetryProducer::run(cfg, rx, stop_rx).await {
            Ok(TelemetryStopReason::Shutdown) => {}
            Ok(TelemetryStopReason::ManifestInvalidated(why)) => {
                eprintln!("[telemetry] {slug}: stopped cleanly ({why})");
            }
            Ok(TelemetryStopReason::MeshEnded) => {
                eprintln!("[telemetry] {slug}: telemetry mesh session ended");
            }
            Err(e) => {
                eprintln!("[telemetry] {slug}: producer error: {e}");
            }
        }
    });

    (Some(tx), Some(stop_tx), Some(handle))
}
fn board_thread(
    entry: riftpipe::boards::list::BoardEntry,
    mut opts: Opts,
    stop: tokio::sync::oneshot::Receiver<()>,
    status: Arc<std::sync::Mutex<riftpipe::boards::run::RunStatus>>,
) {
    use riftpipe::boards::run::BoardRunState;
    use riftpipe::boards::list::Role;
    use std::time::Duration;

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[boards] {}: failed to build runtime: {e}", entry.slug);
            return;
        }
    };

    let dir = entry.dir.to_string_lossy().into_owned();
    rt.block_on(async move {
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        {
            let stopped = stopped.clone();
            tokio::spawn(async move {
                let _ = stop.await;
                stopped.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
            });
        }

        loop {
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            match entry.role {
                Role::Host => {
                    opts.accept = true;
                    opts.access = entry.access.clone();
                    opts.pos = vec![dir.clone()];
                    eprintln!("[boards] {}: starting host in {dir}", entry.slug);
                }
                Role::Join => {
                    opts.restricted = entry.restricted;
                    opts.name = entry.request_name.clone();
                    let link = entry.link.clone().unwrap_or_default();
                    opts.pos = vec![link, dir.clone()];
                    eprintln!("[boards] {}: starting join in {dir}", entry.slug);
                }
            }

            {
                let mut st = status.lock().unwrap();
                st.boards.insert(
                    entry.slug.clone(),
                    BoardRunState {
                        state: "running".to_string(),
                        since: unix_now_secs(),
                        error: None,
                    },
                );
            }

            let discovery = discovery_config(&opts).expect("checked");
            let (session_stop_tx, session_stop_rx) = tokio::sync::oneshot::channel();
            let mut watch_stop = shutdown_rx.clone();
            let stop_bridge = tokio::spawn(async move {
                if *watch_stop.borrow() || watch_stop.changed().await.is_ok() {
                    let _ = session_stop_tx.send(());
                }
            });
            let (telemetry_tx, telemetry_stop_tx, telemetry_task) = if entry.telemetry {
                spawn_board_telemetry(&entry, discovery.clone())
            } else {
                (None, None, None)
            };
            let res = match entry.role {
                Role::Host => {
                    connect_accept(&dir, &opts, discovery, Some(session_stop_rx), telemetry_tx)
                        .await
                }
                Role::Join => {
                    let link = entry.link.as_deref().unwrap_or("");
                    connect_dial(
                        link,
                        &dir,
                        &opts,
                        discovery,
                        Some(session_stop_rx),
                        telemetry_tx,
                    )
                    .await
                }
            };
            stop_bridge.abort();
            if let Some(stop_tx) = telemetry_stop_tx {
                let _ = stop_tx.send(());
            }
            if let Some(handle) = telemetry_task {
                let _ = handle.await;
            }
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }

            let (msg, err_opt) = match res {
                Ok(()) => ("ok".to_string(), None),
                Err(e) => {
                    let s = e.to_string();
                    (s.clone(), Some(s))
                }
            };
            eprintln!(
                "[boards] {}: session ended ({msg}) — restarting in 10 s",
                entry.slug
            );
            {
                let mut st = status.lock().unwrap();
                st.boards.insert(
                    entry.slug.clone(),
                    BoardRunState {
                        state: "retrying".to_string(),
                        since: unix_now_secs(),
                        error: err_opt,
                    },
                );
            }

            let mut watch_sleep = shutdown_rx.clone();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                _ = watch_sleep.changed() => return,
            }
        }
    });
}

/// `riftpipe serve`: static-host `dir` (with SPA index.html fallback) plus SSE
/// change events at `/events` — share/join a folder in another process and
/// `serve` it here for a live-updating static site. Blocks.
fn serve_dir(dir: &str, port: u16) -> Result<(), String> {
    use riftpipe::app::host::Host;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let host = Host::new(dir);
    // Canonicalize so watcher event paths (which come back canonical, e.g.
    // /private/var on macOS) strip cleanly to relative paths.
    let root = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    host.watch(root.clone(), move |p| {
        let rel = p.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
        // Dot-paths are machine-local (same rule as sync) — don't announce them.
        if rel.is_empty() || rel.split('/').any(|c| c.starts_with('.')) {
            return None;
        }
        Some(serde_json::json!({ "type": "change", "path": rel }))
    });
    let server = tiny_http::Server::http(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    eprintln!("[serve] hosting {dir} on http://localhost:{port}  (change events at /events)");
    for request in server.incoming_requests() {
        let host = host.clone();
        // One thread per request: SSE connections block their thread for life.
        std::thread::spawn(move || {
            let path = request.url().split('?').next().unwrap_or("").to_string();
            let r = if path == "/events" {
                host.sse(request)
            } else {
                host.serve_static(request, &path)
            };
            if let Err(e) = r {
                eprintln!("[serve] request error: {e}");
            }
        });
    }
    Ok(())
}

/// Short label for the HUD (file name, not the whole path).
fn basename(p: &str) -> &str {
    std::path::Path::new(p)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(p)
}

/// The shared round loop (file-mirror mode): read the file, run a text-pipe
/// round, write back the merged result. Works over any `Link`.
async fn live_file_loop(file: &str, link: &mut dyn riftpipe::net::Link) -> riftpipe::net::Result<()> {
    use std::time::Duration;
    let mut peer = TextPeer::new(file);
    loop {
        let snapshot = std::fs::read_to_string(file).unwrap_or_default();
        if let Some(merged) = peer.round(link, &snapshot).await? {
            std::fs::write(file, &merged).map_err(riftpipe::net::anyerr)?;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// --------------------------------------------------------------------------
// Offline demos
// --------------------------------------------------------------------------

fn demo_text() {
    let mut a = EgWalkerText::new("alice");
    a.edit_to("hello world");
    let seed = a.encode_full();
    let mut b = EgWalkerText::new("bob");
    let _ = b.merge(&seed);

    let (ba, bb) = (a.version(), b.version());
    a.edit_to("hello brave world");
    b.edit_to("hello world!!!");
    let (da, db) = (a.encode_delta(&ba), b.encode_delta(&bb));
    let _ = a.merge(&db);
    let _ = b.merge(&da);

    println!("riftpipe :: eg-walker text convergence (diamond-types)\n");
    println!("  alice: {:?}", a.content());
    println!("  bob:   {:?}", b.content());
    println!(
        "  converged: {}",
        if a.content() == b.content() { "YES" } else { "NO" }
    );
}

fn validate_connect_opts(opts: &Opts) -> Result<(), &'static str> {
    if opts.accept && opts.once {
        return Err("--once is only supported when joining a board: riftpipe connect <ticket> <dir> --once");
    }
    Ok(())
}

fn build_path_filter(content_root: &std::path::Path, opts: &Opts) -> riftpipe_core::sync::PathFilter {
    let filter_cfg = riftpipe_core::sync::filter::PathFilterConfig {
        no_default_ignore: opts.no_default_ignore,
        ignore_file_rules: Vec::new(),
        exclude_patterns: opts.exclude.clone(),
        include_patterns: opts.include.clone(),
    };
    riftpipe::sync::tree::filter::load_path_filter(content_root, &filter_cfg)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_progress_line(snap: &riftpipe_core::sync::SyncProgressSnapshot) -> Option<String> {
    use riftpipe_core::sync::progress::TransferDirection;
    use riftpipe_core::sync::telemetry::ConnKind;
    if snap.files_sent == 0
        && snap.files_received == 0
        && snap.bytes_sent == 0
        && snap.bytes_received == 0
        && snap.in_flight.is_empty()
    {
        return None;
    }
    let mut parts = Vec::new();
    if snap.files_received > 0 || snap.bytes_received > 0 {
        parts.push(format!(
            "↓{} files ({})",
            snap.files_received,
            format_bytes(snap.bytes_received)
        ));
    }
    if snap.files_sent > 0 || snap.bytes_sent > 0 {
        parts.push(format!(
            "↑{} files ({})",
            snap.files_sent,
            format_bytes(snap.bytes_sent)
        ));
    }
    if let Some(first) = snap.in_flight.first() {
        let pct = if first.total_bytes > 0 {
            ((first.transferred_bytes as u128 * 100) / first.total_bytes as u128).min(100)
        } else {
            100
        };
        let arrow = match first.direction {
            TransferDirection::Receiving => "↓",
            TransferDirection::Sending => "↑",
        };
        parts.push(format!(
            "{arrow}{} {pct}% ({}/{} chunks)",
            first.path, first.chunks_done, first.chunks_total
        ));
    }
    if !snap.peers.is_empty() {
        let kind_label = if snap.peers.iter().any(|p| p.conn_kind == ConnKind::Direct) {
            "direct"
        } else if snap.peers.iter().any(|p| p.conn_kind == ConnKind::Relay) {
            "relay"
        } else {
            "unknown"
        };
        let noun = if snap.peers.len() == 1 { "peer" } else { "peers" };
        parts.push(format!("{} {noun} ({kind_label})", snap.peers.len()));
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("[riftpipe] {}", parts.join(" | ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::progress::{InFlightFile, PeerProgress, SyncProgressSnapshot, TransferDirection};
    use riftpipe_core::sync::telemetry::ConnKind;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_ergonomics_flags_and_aliases() {
        let opts = parse(&s(&[
            "riftpipe",
            "connect",
            "t2.abc",
            "/tmp/dst",
            "--include",
            "*.env",
            "--include",
            "dist/**",
            "--exclude",
            "*.bak",
            "--no-default-ignore",
            "--once",
        ]));
        assert_eq!(opts.pos, vec!["t2.abc", "/tmp/dst"]);
        assert_eq!(opts.include, vec!["*.env", "dist/**"]);
        assert_eq!(opts.exclude, vec!["*.bak"]);
        assert!(opts.no_default_ignore);
        assert!(opts.once);

        let alias = parse(&s(&[
            "riftpipe",
            "connect",
            "t2.abc",
            "/tmp/dst",
            "--include-ignored",
        ]));
        assert!(alias.no_default_ignore);
        assert!(!alias.once);
    }

    #[test]
    fn validate_connect_opts_rejects_accept_with_once() {
        let bad = parse(&s(&["riftpipe", "connect", "--accept", "/tmp/src", "--once"]));
        assert!(validate_connect_opts(&bad).is_err());

        let ok_join = parse(&s(&["riftpipe", "connect", "t2.abc", "/tmp/dst", "--once"]));
        assert!(validate_connect_opts(&ok_join).is_ok());

        let ok_accept = parse(&s(&["riftpipe", "connect", "--accept", "/tmp/src"]));
        assert!(validate_connect_opts(&ok_accept).is_ok());
    }

    #[test]
    fn format_progress_line_renders_in_flight_and_peer_kind() {
        assert_eq!(format_progress_line(&SyncProgressSnapshot::default()), None);
        let snap = SyncProgressSnapshot {
            files_received: 2,
            bytes_received: 18 * 1024 * 1024,
            in_flight: vec![InFlightFile {
                path: "assets/model.bin".to_string(),
                direction: TransferDirection::Receiving,
                total_bytes: 52 * 1024 * 1024,
                transferred_bytes: 18 * 1024 * 1024,
                chunks_done: 37,
                chunks_total: 104,
            }],
            peers: vec![PeerProgress {
                peer_id: [1u8; 32],
                conn_kind: ConnKind::Direct,
                bytes_sent: 0,
                bytes_received: 18 * 1024 * 1024,
                in_sync: false,
            }],
            ..SyncProgressSnapshot::default()
        };
        let line = format_progress_line(&snap).expect("progress line");
        assert!(line.contains("↓2 files (18.0 MiB)"), "line was {line}");
        assert!(line.contains("assets/model.bin 34% (37/104 chunks)"), "line was {line}");
        assert!(line.contains("1 peer (direct)"), "line was {line}");
    }

    #[test]
    fn parse_slice_preserves_pipe_share_and_join_flags() {
        let share_opts = parse_slice(&s(&[
            "notes.md",
            "--pipe",
            "--print-ticket",
            "--metrics",
            "/tmp/a.metrics",
            "--memory",
            "--manifest",
            "/tmp/riftpipe.toml",
            "--process",
            "/tmp/proc",
        ]));
        assert_eq!(share_opts.pos, vec!["notes.md"]);
        assert!(share_opts.pipe);
        assert!(share_opts.print_ticket);
        assert!(share_opts.memory);
        assert_eq!(share_opts.metrics.as_deref(), Some("/tmp/a.metrics"));
        assert_eq!(share_opts.manifest.as_deref(), Some("/tmp/riftpipe.toml"));
        assert_eq!(share_opts.process.as_deref(), Some("/tmp/proc"));

        let join_opts = parse_slice(&s(&["TICKET123", "notes.md", "--pipe", "--metrics", "/tmp/b.metrics"]));
        assert_eq!(join_opts.pos, vec!["TICKET123", "notes.md"]);
        assert!(join_opts.pipe);
        assert_eq!(join_opts.metrics.as_deref(), Some("/tmp/b.metrics"));
    }

    #[tokio::test]
    async fn cmd_pipe_help_and_error_exit_codes() {
        assert_eq!(cmd_pipe(&s(&["-h"])).await, 0);
        assert_eq!(cmd_pipe(&s(&["--help"])).await, 0);
        assert_eq!(cmd_pipe(&s(&[])).await, 2);
        assert_eq!(cmd_pipe(&s(&["unknown"])).await, 2);
        assert_eq!(cmd_pipe(&s(&["share"])).await, 2);
        assert_eq!(cmd_pipe(&s(&["join"])).await, 2);
        assert_eq!(cmd_pipe(&s(&["join", "only-ticket"])).await, 2);
    }
}

