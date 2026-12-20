//! Thin CLI subcommand for `riftpipe telemetry collector <init|run|status>`.
//!
//! Strictly uses public `riftpipe` and `riftpipe_core` APIs.

use std::path::PathBuf;
use std::time::Duration;

use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::{hex_encode, parse_hex};
use riftpipe::sync::telemetry_collector::{
    collector_status, init_collector_dir, NdjsonFileSink, NoopTelemetrySink, StdoutTelemetrySink,
    TelemetryCollector, TelemetryCollectorConfig, TelemetrySink, DEFAULT_COLLECTOR_CHECKPOINT_PATH,
    DEFAULT_COLLECTOR_POLL_INTERVAL,
};
use riftpipe_core::security::identity::DeviceId;
use url::Url;

pub async fn run(args: &[String]) -> i32 {
    match args.get(2).map(String::as_str) {
        Some("collector") => run_collector(&args[3..]).await,
        Some("-h" | "--help" | "help") | None => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("[riftpipe] telemetry: unknown subcommand {other:?}");
            print_usage();
            2
        }
    }
}

async fn run_collector(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("init") => cmd_init(&args[1..]),
        Some("status") => cmd_status(&args[1..]),
        Some("run") => cmd_run(&args[1..]).await,
        Some("-h" | "--help" | "help") | None => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("[riftpipe] telemetry collector: unknown subcommand {other:?}");
            print_usage();
            2
        }
    }
}

fn print_usage() {
    eprintln!("usage:");
    eprintln!("  riftpipe telemetry collector init <dir> [--invite] [--ttl <dur>] [--by <name>] [--json]");
    eprintln!("  riftpipe telemetry collector status <dir> [--checkpoint <rel-path>] [--json]");
    eprintln!("  riftpipe telemetry collector run <dir> [--out <ndjson-path> | --stdout | --noop] [--checkpoint <rel-path>] [--poll-ms <ms>] [--no-invite-host] [--by <name>] [--allow-device <64-hex>]... [--relay <url>] [--pkarr-relay <url>|none]...");
}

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
    if let Some(first) = discovery.pkarr_relays.as_ref().and_then(|v| v.first()) {
        if let Ok(u) = Url::parse(first) {
            iroh_net = iroh_net.with_pkarr(u);
            customized = true;
        }
    }
    Ok((discovery, customized.then_some(iroh_net)))
}

fn cmd_init(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut create_invite = false;
    let mut ttl_ms: Option<u64> = None;
    let mut by: Option<String> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--invite" => create_invite = true,
            "--json" => json = true,
            "--ttl" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --ttl requires a value");
                    return 2;
                };
                match parse_ttl_ms(val) {
                    Ok(ms) => ttl_ms = Some(ms),
                    Err(e) => {
                        eprintln!("[riftpipe] {e}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--by" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --by requires a value");
                    return 2;
                };
                by = Some(val.clone());
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] telemetry collector init: unknown flag {s:?}");
                return 2;
            }
            pos if dir.is_none() => dir = Some(PathBuf::from(pos)),
            other => {
                eprintln!("[riftpipe] telemetry collector init: unexpected argument {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(dir) = dir else {
        eprintln!("[riftpipe] telemetry collector init: missing <dir>");
        print_usage();
        return 2;
    };

    match init_collector_dir(&dir, create_invite, ttl_ms, by.as_deref()) {
        Ok(summary) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).expect("serialize init summary")
                );
            } else {
                println!("collector initialized: {}", summary.dir.display());
                println!("  board_fp:  {}", summary.board_fp);
                println!("  device_id: {}", summary.device_id);
                if let Some(ref link) = summary.invite_link {
                    println!("  invite:    {link}");
                }
            }
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] telemetry collector init: {e}");
            1
        }
    }
}

fn cmd_status(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut checkpoint = DEFAULT_COLLECTOR_CHECKPOINT_PATH.to_string();
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--checkpoint" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --checkpoint requires a value");
                    return 2;
                };
                checkpoint = val.clone();
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] telemetry collector status: unknown flag {s:?}");
                return 2;
            }
            pos if dir.is_none() => dir = Some(PathBuf::from(pos)),
            other => {
                eprintln!("[riftpipe] telemetry collector status: unexpected argument {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(dir) = dir else {
        eprintln!("[riftpipe] telemetry collector status: missing <dir>");
        print_usage();
        return 2;
    };

    match collector_status(&dir, &checkpoint) {
        Ok(st) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&st).expect("serialize collector status")
                );
            } else {
                println!("collector: {}", st.dir.display());
                println!("  board_fp:           {}", st.board_fp);
                println!("  device_id:          {}", st.device_id);
                println!("  running:            {}", st.running);
                println!("  boards:             {}", st.boards);
                println!("  devices:            {}", st.devices);
                println!("  segments:           {} ({} bytes)", st.segments, st.wal_bytes);
                println!(
                    "  checkpoint:         {} ({} paths)",
                    if st.checkpoint_present { "present" } else { "absent" },
                    st.checkpoint_paths
                );
                println!("  live_invites:       {}", st.live_invites);
                println!("  authorized_members: {}", st.authorized_members);
            }
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] telemetry collector status: {e}");
            1
        }
    }
}

enum SinkChoice {
    Noop,
    Stdout,
    Ndjson(PathBuf),
}

async fn cmd_run(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut sink_choice = SinkChoice::Noop;
    let mut checkpoint = DEFAULT_COLLECTOR_CHECKPOINT_PATH.to_string();
    let mut poll_interval = DEFAULT_COLLECTOR_POLL_INTERVAL;
    let mut enable_invite_host = true;
    let mut by_name = "collector".to_string();
    let mut allowlisted: Vec<DeviceId> = Vec::new();
    let mut relay: Option<String> = None;
    let mut pkarr_relays: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stdout" => sink_choice = SinkChoice::Stdout,
            "--noop" => sink_choice = SinkChoice::Noop,
            "--no-invite-host" => enable_invite_host = false,
            "--out" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --out requires a file path");
                    return 2;
                };
                sink_choice = SinkChoice::Ndjson(PathBuf::from(val));
                i += 1;
            }
            "--checkpoint" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --checkpoint requires a relative path");
                    return 2;
                };
                checkpoint = val.clone();
                i += 1;
            }
            "--poll-ms" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --poll-ms requires a number");
                    return 2;
                };
                match val.parse::<u64>() {
                    Ok(ms) if ms > 0 => poll_interval = Duration::from_millis(ms),
                    _ => {
                        eprintln!("[riftpipe] invalid --poll-ms {val:?}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--by" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --by requires a name");
                    return 2;
                };
                by_name = val.clone();
                i += 1;
            }
            "--allow-device" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --allow-device requires a 64-hex device id");
                    return 2;
                };
                let Some(dev) = parse_hex::<32>(val) else {
                    eprintln!("[riftpipe] invalid --allow-device {val:?}: expected 64 hex chars");
                    return 2;
                };
                allowlisted.push(dev);
                i += 1;
            }
            "--relay" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --relay requires a URL");
                    return 2;
                };
                relay = Some(val.clone());
                i += 1;
            }
            "--pkarr-relay" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --pkarr-relay requires a URL or 'none'");
                    return 2;
                };
                pkarr_relays.push(val.clone());
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] telemetry collector run: unknown flag {s:?}");
                return 2;
            }
            pos if dir.is_none() => dir = Some(PathBuf::from(pos)),
            other => {
                eprintln!("[riftpipe] telemetry collector run: unexpected argument {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(dir) = dir else {
        eprintln!("[riftpipe] telemetry collector run: missing <dir>");
        print_usage();
        return 2;
    };

    let (discovery, iroh_net) = match build_net_config(relay.as_deref(), &pkarr_relays) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[riftpipe] {e}");
            return 2;
        }
    };

    let mut cfg = TelemetryCollectorConfig::new(dir.clone(), discovery);
    cfg.iroh_net = iroh_net;
    cfg.checkpoint_rel_path = checkpoint;
    cfg.poll_interval = poll_interval;
    cfg.enable_invite_host = enable_invite_host;
    cfg.invite_by_name = by_name;
    cfg.allowlisted_devices = allowlisted;

    let sink: Box<dyn TelemetrySink> = match sink_choice {
        SinkChoice::Noop => Box::new(NoopTelemetrySink),
        SinkChoice::Stdout => Box::new(StdoutTelemetrySink),
        SinkChoice::Ndjson(path) => Box::new(NdjsonFileSink::new(path)),
    };

    let handle = match TelemetryCollector::start(cfg, sink).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] telemetry collector run: {e}");
            return 1;
        }
    };

    eprintln!(
        "[telemetry-collector] running on {} (board_fp={}, invite_host={})",
        dir.display(),
        handle.board_fp(),
        handle.invite_host().is_some()
    );

    let req_watcher = handle.invite_host().map(|ih| {
        let mut rx = ih.subscribe_requests();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                for req in rx.borrow().iter() {
                    eprintln!(
                        "[telemetry-collector] pending invite request from {} ({}) safety_code={}",
                        hex_encode(&req.device),
                        req.name,
                        req.safety_code
                    );
                }
            }
        })
    });

    let _ = tokio::signal::ctrl_c().await;
    eprintln!("[telemetry-collector] shutting down...");
    if let Some(t) = req_watcher {
        t.abort();
    }
    if let Err(e) = handle.shutdown().await {
        eprintln!("[riftpipe] telemetry collector shutdown error: {e}");
        return 1;
    }
    0
}
