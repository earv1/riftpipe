//! Thin CLI subcommand for `riftpipe invite <create|list|revoke|serve|join>`.
//!
//! Strictly uses public `riftpipe` and `riftpipe_core` APIs.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::{
    create_invite_with_opts, hex_encode, list_live_invites, load_auth_session, now_ms, parse_hex,
    revoke_invite_on_disk, CreateInviteOpts, InviteHost, InviteHostConfig, InviteJoinConfig,
    InviteJoiner,
};
use riftpipe::sync::mesh::{load_or_create_device, read_host, HostFile};
use riftpipe::sync::share_control;
use riftpipe::sync::share_format::{self, OutputFormat};
use riftpipe::sync::share_registry;
use riftpipe::sync::share_session::{
    self, DEFAULT_INVITE_MAX_USES, DEFAULT_INVITE_TTL_MS,
};
use riftpipe_core::security::identity::{DeviceId, DeviceKey};
use riftpipe_core::security::invite::{ApprovalPolicy, InviteId, InviteOutcome, INVITE_TTL_MS};
use tokio::io::{AsyncBufReadExt, BufReader};
use url::Url;

pub async fn run(args: &[String]) -> i32 {
    match args.get(2).map(String::as_str) {
        Some("create") => cmd_create(&args[3..]),
        Some("add") => cmd_add(&args[3..]),
        Some("list") => cmd_list(&args[3..]),
        Some("revoke") => cmd_revoke(&args[3..]),
        Some("serve") => cmd_serve(&args[3..]).await,
        Some("join") => cmd_join(&args[3..]).await,
        Some("-h" | "--help" | "help") | None => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("[riftpipe] invite: unknown subcommand {other:?}");
            print_usage();
            2
        }
    }
}

fn print_usage() {
    eprintln!("usage:");
    eprintln!("  riftpipe invite add [id] [--state-dir <path>] [--ttl <dur>] [--uses <N>] [--auto-approve] [--format <text|md|json>]");
    eprintln!("  riftpipe invite create [<dir>] [--state-dir <path>] [--ttl <dur>] [--max-uses <N|unlimited>] [--auto-approve] [--target <name>] [--title <text>] [--by <name>]");
    eprintln!("  riftpipe invite list [<id|dir>] [--state-dir <path>] [--json]");
    eprintln!("  riftpipe invite revoke <invite-id> [<id>] [--state-dir <path>]  (or: revoke <dir> <invite-id>)");
    eprintln!("  riftpipe invite serve [<dir>] [--state-dir <path>] [--by <name>] [--approve <device-hex>]... [--deny <device-hex>]... [--relay <url>] [--pkarr-relay <url>]...");
    eprintln!("  riftpipe invite join <inv1-link> [--dir <dir>] [--name <text>] [--relay <url>] [--pkarr-relay <url>]...");
    eprintln!();
    eprintln!("  --ttl <dur>  duration like 30s, 15m, 2h, 7d (or plain seconds); default 24h");
}

/// Parse a human duration (`30s`, `15m`, `2h`, `7d`) or plain seconds into milliseconds.
fn parse_ttl_ms(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty --ttl".into());
    }
    let (num_str, mult_ms): (&str, u64) = if let Some(v) = s.strip_suffix("ms") {
        (v, 1)
    } else if let Some(v) = s.strip_suffix('s') {
        (v, 1_000)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3_600_000)
    } else if let Some(v) = s.strip_suffix('d') {
        (v, 86_400_000)
    } else {
        (s, 1_000)
    };
    let n: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid --ttl {s:?}: expected e.g. 30s, 15m, 2h, 7d"))?;
    n.checked_mul(mult_ms)
        .filter(|&ms| ms > 0)
        .ok_or_else(|| format!("invalid --ttl {s:?}: must be > 0"))
}

fn load_board_host(dir: &Path) -> Result<HostFile, String> {
    match read_host(dir) {
        Ok(Some(host)) => Ok(host),
        Ok(None) => Err(format!(
            "no board host identity in {} (.riftpipe-host[.v2] missing; run `riftpipe connect --accept {}` first)",
            dir.display(),
            dir.display()
        )),
        Err(e) => Err(format!("could not read host identity in {}: {e}", dir.display())),
    }
}

fn parse_http_url(flag: &str, raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|e| format!("invalid {flag} URL {raw:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("{flag} URL must be http:// or https://, got {raw:?}"));
    }
    Ok(u)
}

fn build_net_config(
    relay: Option<&str>,
    pkarr_relays: &[String],
) -> Result<(DiscoveryConfig, Option<IrohNet>), String> {
    let mut discovery = DiscoveryConfig::default();
    if !pkarr_relays.is_empty() {
        if pkarr_relays.iter().any(|r| r == "none") {
            discovery.pkarr_relays = Some(Vec::new());
        } else {
            let mut parsed = Vec::with_capacity(pkarr_relays.len());
            for raw in pkarr_relays {
                let u = parse_http_url("--pkarr-relay", raw)?;
                parsed.push(u.to_string());
            }
            discovery.pkarr_relays = Some(parsed);
        }
    }

    let mut iroh_net = IrohNet::from_env();
    let mut customized = false;
    if let Some(raw) = relay {
        iroh_net = iroh_net.with_relay(parse_http_url("--relay", raw)?);
        customized = true;
    }
    if iroh_net.pkarr.is_none() {
        if let Some(first) = pkarr_relays.iter().find(|r| r.as_str() != "none") {
            iroh_net = iroh_net.with_pkarr(parse_http_url("--pkarr-relay", first)?);
            customized = true;
        }
    }
    let iroh_net_opt = if customized || iroh_net.relay.is_some() || iroh_net.pkarr.is_some() {
        Some(iroh_net)
    } else {
        None
    };
    Ok((discovery, iroh_net_opt))
}

fn cmd_create(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut ttl_ms = INVITE_TTL_MS;
    let mut target: Option<String> = None;
    let mut title = String::new();
    let mut by_name = String::new();
    let mut max_uses: Option<u32> = None;
    let mut approval = ApprovalPolicy::Manual;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --state-dir requires a path");
                    return 2;
                };
                state_dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--ttl" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --ttl requires a value");
                    return 2;
                };
                match parse_ttl_ms(v) {
                    Ok(ms) => ttl_ms = ms,
                    Err(e) => {
                        eprintln!("[riftpipe] invite create: {e}");
                        return 2;
                    }
                }
                i += 2;
            }
            "--max-uses" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --max-uses requires <N|unlimited>");
                    return 2;
                };
                if v.eq_ignore_ascii_case("unlimited") {
                    max_uses = None;
                } else {
                    match v.parse::<u32>() {
                        Ok(n) if n > 0 => max_uses = Some(n),
                        _ => {
                            eprintln!("[riftpipe] invite create: invalid --max-uses {v:?} (expected positive integer or `unlimited`)");
                            return 2;
                        }
                    }
                }
                i += 2;
            }
            "--auto-approve" => {
                approval = ApprovalPolicy::Auto;
                i += 1;
            }
            "--target" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --target requires a value");
                    return 2;
                };
                target = Some(v.clone());
                i += 2;
            }
            "--title" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --title requires a value");
                    return 2;
                };
                title = v.clone();
                i += 2;
            }
            "--by" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite create: --by requires a value");
                    return 2;
                };
                by_name = v.clone();
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite create: unknown flag {s:?}");
                return 2;
            }
            s if dir.is_none() => {
                dir = Some(PathBuf::from(s));
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] invite create: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let Some(dir) = state_dir.or(dir) else {
        eprintln!("[riftpipe] invite create: <dir> or --state-dir is required");
        print_usage();
        return 2;
    };

    let host = match load_board_host(&dir) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] invite create: {e}");
            return 1;
        }
    };
    let key = match load_or_create_device(&dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] invite create: could not load device key: {e}");
            return 1;
        }
    };
    let auth = match load_auth_session(&dir, &host.board, &key) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[riftpipe] invite create: {e}");
            return 1;
        }
    };

    let opts = CreateInviteOpts {
        ttl_ms,
        target: target.as_deref(),
        title: (!title.is_empty()).then_some(title.as_str()),
        by_name: (!by_name.is_empty()).then_some(by_name.as_str()),
        max_uses,
        approval,
        grant_role: riftpipe_core::security::identity::Role::Member,
        drop_prefix: None,
    };

    match create_invite_with_opts(&dir, &host.board, &auth, &key, opts, now_ms()) {
        Ok((link, _rec)) => {
            println!("{}", link.encode());
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] invite create: {e}");
            1
        }
    }
}

fn cmd_add(args: &[String]) -> i32 {
    let mut id: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut ttl_ms = DEFAULT_INVITE_TTL_MS;
    let mut max_uses = DEFAULT_INVITE_MAX_USES;
    let mut auto_approve = false;
    let mut format = OutputFormat::Text;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite add: --state-dir requires a path");
                    return 2;
                };
                state_dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--ttl" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite add: --ttl requires a value");
                    return 2;
                };
                match share_session::parse_duration_ms(v) {
                    Ok(ms) => ttl_ms = ms,
                    Err(e) => {
                        eprintln!("[riftpipe] invite add: {e}");
                        return 2;
                    }
                }
                i += 2;
            }
            "--uses" | "--max-uses" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite add: --uses requires an integer (0 = unlimited)");
                    return 2;
                };
                if v.eq_ignore_ascii_case("unlimited") {
                    max_uses = None;
                } else {
                    match v.parse::<u32>() {
                        Ok(0) => max_uses = None,
                        Ok(n) => max_uses = Some(n),
                        Err(_) => {
                            eprintln!("[riftpipe] invite add: invalid --uses {v:?} (expected non-negative integer; 0 = unlimited)");
                            return 2;
                        }
                    }
                }
                i += 2;
            }
            "--auto-approve" => {
                auto_approve = true;
                i += 1;
            }
            "--format" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite add: --format requires text|md|json");
                    return 2;
                };
                match OutputFormat::parse(v) {
                    Ok(f) => format = f,
                    Err(e) => {
                        eprintln!("[riftpipe] invite add: {e}");
                        return 2;
                    }
                }
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite add: unknown flag {s:?}");
                return 2;
            }
            s if id.is_none() => {
                id = Some(s.to_string());
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] invite add: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let cwd = std::env::current_dir().ok();
    match share_control::add_share_invite(
        id.as_deref(),
        state_dir.as_deref(),
        cwd.as_deref(),
        ttl_ms,
        max_uses,
        auto_approve,
    ) {
        Ok(inv) => {
            println!(
                "{}",
                share_format::format_invite_output(
                    &inv.share_id,
                    &inv.invite_link,
                    &inv.invite_id,
                    inv.expires_at_ms,
                    inv.ttl_ms,
                    inv.max_uses,
                    inv.auto_approve,
                    format,
                )
            );
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] invite add: {e}");
            1
        }
    }
}

fn cmd_list(args: &[String]) -> i32 {
    let mut query: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite list: --state-dir requires a path");
                    return 2;
                };
                state_dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite list: unknown flag {s:?}");
                return 2;
            }
            s if query.is_none() => {
                query = Some(s.to_string());
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] invite list: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let dir = if let Some(sd) = state_dir {
        sd
    } else if let Some(ref q) = query {
        let p = PathBuf::from(q);
        if p.is_dir() && read_host(&p).ok().flatten().is_some() {
            p
        } else {
            let cwd = std::env::current_dir().ok();
            match share_registry::resolve_share(Some(q), None, cwd.as_deref()) {
                Ok((entry, _)) => entry.state_dir,
                Err(e) => {
                    eprintln!("[riftpipe] invite list: {e}");
                    return 1;
                }
            }
        }
    } else {
        let cwd = std::env::current_dir().ok();
        match share_registry::resolve_share(None, None, cwd.as_deref()) {
            Ok((entry, _)) => entry.state_dir,
            Err(e) => {
                eprintln!("[riftpipe] invite list: {e}");
                return 1;
            }
        }
    };

    let host = match load_board_host(&dir) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] invite list: {e}");
            return 1;
        }
    };
    let key = match load_or_create_device(&dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] invite list: could not load device key: {e}");
            return 1;
        }
    };
    let auth = match load_auth_session(&dir, &host.board, &key) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[riftpipe] invite list: {e}");
            return 1;
        }
    };
    let now = now_ms();
    let invites = list_live_invites(&dir, &host.board, &auth, &key, now);

    if json {
        match serde_json::to_string_pretty(&invites) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("[riftpipe] invite list: serialize error: {e}");
                return 1;
            }
        }
        return 0;
    }

    if invites.is_empty() {
        println!("no active invites");
        return 0;
    }

    for inv in invites {
        let rem_s = inv.expires_ms.saturating_sub(now) / 1000;
        let target = inv.target.as_deref().unwrap_or("-");
        let by = if inv.by_name.is_empty() {
            &inv.by[..12.min(inv.by.len())]
        } else {
            inv.by_name.as_str()
        };
        let title = if inv.title.is_empty() { "-" } else { inv.title.as_str() };
        let max_label = inv
            .max_uses
            .map(|m| m.to_string())
            .unwrap_or_else(|| "unlimited".to_string());
        let approval_label = if inv.auto_approve { "auto" } else { "manual" };
        println!(
            "{}  expires={}s  uses={}/{}  approval={}  by={}  target={}  title={}",
            inv.id, rem_s, inv.uses, max_label, approval_label, by, target, title
        );
    }
    0
}

fn cmd_revoke(args: &[String]) -> i32 {
    let mut state_dir: Option<PathBuf> = None;
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite revoke: --state-dir requires a path");
                    return 2;
                };
                state_dir = Some(PathBuf::from(v));
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite revoke: unknown flag {s:?}");
                return 2;
            }
            s => {
                pos.push(s);
                i += 1;
            }
        }
    }

    let cwd = std::env::current_dir().ok();

    // Share-registry-aware resolution for `invite revoke <invite-id> [id] [--state-dir <path>]`
    // while preserving 100% backwards compatibility with legacy `invite revoke <dir> <invite-id>`.
    let legacy_pair: Option<(PathBuf, &str)> = match (&state_dir, pos.as_slice()) {
        (Some(sd), [id]) => {
            if share_registry::ShareMetadata::load(sd).ok().flatten().is_some() {
                None
            } else {
                Some((sd.clone(), *id))
            }
        }
        (Some(sd), [_dir, id]) => Some((sd.clone(), *id)),
        (None, [dir_s, id])
            if Path::new(dir_s).is_dir() && read_host(Path::new(dir_s)).ok().flatten().is_some() =>
        {
            Some((PathBuf::from(dir_s), *id))
        }
        _ => None,
    };

    if legacy_pair.is_none() {
        let (invite_q, share_q): (&str, Option<&str>) = match (&state_dir, pos.as_slice()) {
            (Some(_), [inv_id]) => (*inv_id, None),
            (None, [inv_id]) => (*inv_id, None),
            (None, [a, b]) => {
                // Support both `<invite-id> <share-id>` and `<share-id> <32-hex-invite-id>`.
                if parse_hex::<16>(b).is_some() && parse_hex::<16>(a).is_none() {
                    (*b, Some(*a))
                } else {
                    (*a, Some(*b))
                }
            }
            _ => {
                eprintln!("[riftpipe] invite revoke: expected <invite-id> [<id>] [--state-dir <path>] (or [<dir>] <invite-id>)");
                print_usage();
                return 2;
            }
        };
        return match share_control::revoke_share_invite(
            invite_q,
            share_q,
            state_dir.as_deref(),
            cwd.as_deref(),
        ) {
            Ok(true) => {
                println!("revoked {invite_q}");
                0
            }
            Ok(false) => {
                eprintln!("[riftpipe] invite revoke: invite {invite_q} not found or not revocable");
                1
            }
            Err(e) => {
                eprintln!("[riftpipe] invite revoke: {e}");
                1
            }
        };
    }

    let (dir_buf, id_s) = legacy_pair.expect("checked is_some");

    let dir = dir_buf.as_path();
    let Some(invite_id): Option<InviteId> = parse_hex::<16>(id_s) else {
        eprintln!("[riftpipe] invite revoke: invalid invite-id {id_s:?} (expected 32 hex chars)");
        return 2;
    };

    let host = match load_board_host(dir) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] invite revoke: {e}");
            return 1;
        }
    };
    let key = match load_or_create_device(dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] invite revoke: could not load device key: {e}");
            return 1;
        }
    };
    let auth = match load_auth_session(dir, &host.board, &key) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[riftpipe] invite revoke: {e}");
            return 1;
        }
    };
    match revoke_invite_on_disk(dir, &host.board, &auth, &key, &invite_id, now_ms()) {
        Ok(true) => {
            println!("revoked {}", hex_encode(&invite_id));
            0
        }
        Ok(false) => {
            eprintln!("[riftpipe] invite revoke: invite {} not found or not revocable", hex_encode(&invite_id));
            1
        }
        Err(e) => {
            eprintln!("[riftpipe] invite revoke: {e}");
            1
        }
    }
}

async fn cmd_serve(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut by_name = String::new();
    let mut auto_approve: HashSet<DeviceId> = HashSet::new();
    let mut auto_deny: HashSet<DeviceId> = HashSet::new();
    let mut relay: Option<String> = None;
    let mut pkarr_relays: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --state-dir requires a path");
                    return 2;
                };
                state_dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--by" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --by requires a value");
                    return 2;
                };
                by_name = v.clone();
                i += 2;
            }
            "--approve" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --approve requires <device-hex>");
                    return 2;
                };
                let Some(id) = parse_hex::<32>(v) else {
                    eprintln!("[riftpipe] invite serve: invalid --approve device hex {v:?}");
                    return 2;
                };
                auto_approve.insert(id);
                i += 2;
            }
            "--deny" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --deny requires <device-hex>");
                    return 2;
                };
                let Some(id) = parse_hex::<32>(v) else {
                    eprintln!("[riftpipe] invite serve: invalid --deny device hex {v:?}");
                    return 2;
                };
                auto_deny.insert(id);
                i += 2;
            }
            "--relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --relay requires a URL");
                    return 2;
                };
                relay = Some(v.clone());
                i += 2;
            }
            "--pkarr-relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite serve: --pkarr-relay requires a URL or `none`");
                    return 2;
                };
                pkarr_relays.push(v.clone());
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite serve: unknown flag {s:?}");
                return 2;
            }
            s if dir.is_none() => {
                dir = Some(PathBuf::from(s));
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] invite serve: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let Some(dir) = state_dir.or(dir) else {
        eprintln!("[riftpipe] invite serve: <dir> or --state-dir is required");
        print_usage();
        return 2;
    };

    let host_file = match load_board_host(&dir) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] invite serve: {e}");
            return 1;
        }
    };
    let (discovery, iroh_net) = match build_net_config(relay.as_deref(), &pkarr_relays) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[riftpipe] invite serve: {e}");
            return 2;
        }
    };

    let cfg = InviteHostConfig {
        dir: dir.clone(),
        board: host_file.board,
        exts: Vec::new(),
        discovery,
        iroh_net,
        endpoint_key: Some(host_file.secret_key()),
        device_key: None,
        by_name: by_name.clone(),
        grant_notify: None,
    };

    let host = match InviteHost::start(cfg).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] invite serve: {e}");
            return 1;
        }
    };
    eprintln!(
        "[invite] serving invites for {} (Ctrl-C to stop; type `approve <device-hex>` or `deny <device-hex>`)",
        dir.display()
    );

    let mut req_rx = host.subscribe_requests();
    let mut seen: HashSet<DeviceId> = HashSet::new();
    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("[invite] shutting down");
                break;
            }
            changed = req_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let pending = req_rx.borrow().clone();
                for req in pending {
                    if !seen.insert(req.device) {
                        continue;
                    }
                    println!(
                        "request device={} safety_code={} name={:?}",
                        req.device_hex, req.safety_code, req.name
                    );
                    if auto_approve.contains(&req.device) {
                        match host.approve(req.device, None).await {
                            Ok(true) => println!("approved {}", req.device_hex),
                            Ok(false) => eprintln!("[invite] {} no longer pending", req.device_hex),
                            Err(e) => eprintln!("[invite] approve {} failed: {e}", req.device_hex),
                        }
                    } else if auto_deny.contains(&req.device) {
                        match host.deny(req.device, None).await {
                            Ok(true) => println!("denied {}", req.device_hex),
                            Ok(false) => eprintln!("[invite] {} no longer pending", req.device_hex),
                            Err(e) => eprintln!("[invite] deny {} failed: {e}", req.device_hex),
                        }
                    }
                }
            }
            line = stdin_lines.next_line(), if stdin_open => {
                match line {
                    Ok(Some(line)) => {
                        let mut parts = line.split_whitespace();
                        match (parts.next(), parts.next()) {
                            (Some("approve"), Some(hex)) => {
                                if let Some(dev) = parse_hex::<32>(hex) {
                                    match host.approve(dev, None).await {
                                        Ok(true) => println!("approved {hex}"),
                                        Ok(false) => eprintln!("[invite] {hex} is not pending"),
                                        Err(e) => eprintln!("[invite] approve failed: {e}"),
                                    }
                                } else {
                                    eprintln!("[invite] invalid device hex: {hex}");
                                }
                            }
                            (Some("deny"), Some(hex)) => {
                                if let Some(dev) = parse_hex::<32>(hex) {
                                    match host.deny(dev, None).await {
                                        Ok(true) => println!("denied {hex}"),
                                        Ok(false) => eprintln!("[invite] {hex} is not pending"),
                                        Err(e) => eprintln!("[invite] deny failed: {e}"),
                                    }
                                } else {
                                    eprintln!("[invite] invalid device hex: {hex}");
                                }
                            }
                            (Some("list"), _) => {
                                let pending = host.pending_requests();
                                if pending.is_empty() {
                                    println!("no pending requests");
                                } else {
                                    for req in pending {
                                        println!(
                                            "pending device={} safety_code={} name={:?}",
                                            req.device_hex, req.safety_code, req.name
                                        );
                                    }
                                }
                            }
                            (None, _) => {}
                            _ => eprintln!("[invite] commands: approve <device-hex> | deny <device-hex> | list"),
                        }
                    }
                    Ok(None) | Err(_) => {
                        // Non-interactive stdin closed; keep serving until Ctrl-C.
                        stdin_open = false;
                    }
                }
            }
        }
    }

    host.shutdown().await;
    0
}

async fn cmd_join(args: &[String]) -> i32 {
    let mut link: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut name = String::new();
    let mut relay: Option<String> = None;
    let mut pkarr_relays: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite join: --dir requires a path");
                    return 2;
                };
                dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--name" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite join: --name requires a value");
                    return 2;
                };
                name = v.clone();
                i += 2;
            }
            "--relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite join: --relay requires a URL");
                    return 2;
                };
                relay = Some(v.clone());
                i += 2;
            }
            "--pkarr-relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] invite join: --pkarr-relay requires a URL or `none`");
                    return 2;
                };
                pkarr_relays.push(v.clone());
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] invite join: unknown flag {s:?}");
                return 2;
            }
            s if link.is_none() => {
                link = Some(s.to_string());
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] invite join: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let Some(link) = link else {
        eprintln!("[riftpipe] invite join: <inv1-link> is required");
        print_usage();
        return 2;
    };

    let device_key = match &dir {
        Some(d) => {
            let _ = std::fs::create_dir_all(d);
            match load_or_create_device(d) {
                Ok(k) => k,
                Err(e) => {
                    eprintln!("[riftpipe] invite join: could not load device key: {e}");
                    return 1;
                }
            }
        }
        None => DeviceKey::generate(),
    };

    let (discovery, iroh_net) = match build_net_config(relay.as_deref(), &pkarr_relays) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[riftpipe] invite join: {e}");
            return 2;
        }
    };

    let device_hex = hex_encode(&device_key.id());
    let joiner = match InviteJoiner::start(InviteJoinConfig {
        link,
        name,
        device_key,
        discovery,
        iroh_net,
    })
    .await
    {
        Ok(j) => j,
        Err(e) => {
            eprintln!("[riftpipe] invite join: {e}");
            return 2;
        }
    };

    eprintln!("device_id:   {device_hex}");
    eprintln!("safety_code: {}", joiner.safety_code());

    let outcome = tokio::select! {
        out = joiner.wait() => Some(out),
        _ = tokio::signal::ctrl_c() => None,
    };

    match outcome {
        Some(InviteOutcome::Approved { link, by_name }) => {
            if !by_name.is_empty() {
                eprintln!("[invite] approved by {by_name}");
            }
            println!("{link}");
            0
        }
        Some(InviteOutcome::Denied { by_name }) => {
            if by_name.is_empty() {
                eprintln!("[invite] denied");
            } else {
                eprintln!("[invite] denied by {by_name}");
            }
            1
        }
        Some(InviteOutcome::Expired) => {
            eprintln!("[invite] expired");
            1
        }
        Some(InviteOutcome::Revoked) => {
            eprintln!("[invite] revoked");
            1
        }
        None => {
            eprintln!("[invite] cancelled");
            130
        }
    }
}
