//! Thin CLI subcommand for `riftpipe telemetry collector <init|run|status>`.
//!
//! Strictly uses public `riftpipe` and `riftpipe_core` APIs.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::{hex_encode, parse_hex};
use riftpipe::sync::telemetry_collector::{
    collector_status, init_collector_dir, init_collector_dir_if_needed,
    spawn_collector_health_server, NdjsonFileSink, NoopTelemetrySink, StdoutTelemetrySink,
    TelemetryCollector, TelemetryCollectorConfig, TelemetrySink, DEFAULT_COLLECTOR_CHECKPOINT_PATH,
    DEFAULT_COLLECTOR_POLL_INTERVAL,
};
#[cfg(feature = "telemetry-postgres")]
use riftpipe::sync::telemetry_postgres::{
    PostgresTelemetryConfig, PostgresTelemetrySink, DEFAULT_PG_SCHEMA, DEFAULT_PG_TABLE,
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
    eprintln!("  riftpipe telemetry collector run <dir> [--out <ndjson-path> | --stdout | --noop | --postgres | --postgres-url <url>] [--pg-schema <name>] [--pg-table <name>] [--auto-init] [--health-port <port>] [--checkpoint <rel-path>] [--poll-ms <ms>] [--no-invite-host] [--by <name>] [--allow-device <64-hex>]... [--relay <url>] [--pkarr-relay <url>|none]...");
    eprintln!("  env: RIFTPIPE_TELEMETRY_ALLOW_DEVICES=<comma/space-separated 64-hex device ids>");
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

fn parse_allow_devices_env(raw: &str) -> Result<Vec<DeviceId>, String> {
    let mut out = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let tok = token.trim();
        if tok.is_empty() {
            continue;
        }
        let dev = parse_hex::<32>(tok).ok_or_else(|| {
            format!(
                "invalid device id {tok:?} in RIFTPIPE_TELEMETRY_ALLOW_DEVICES: expected 64 hex chars"
            )
        })?;
        if !out.contains(&dev) {
            out.push(dev);
        }
    }
    Ok(out)
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn cmd_run(args: &[String]) -> i32 {
    let mut dir: Option<PathBuf> = None;
    let mut non_pg_sink: Option<SinkChoice> = None;
    let mut pg_enabled = false;
    let mut pg_url: Option<String> = None;
    let mut pg_schema: Option<String> = None;
    let mut pg_table: Option<String> = None;
    let mut auto_init = false;
    let mut health_port: Option<u16> = None;
    let mut checkpoint = DEFAULT_COLLECTOR_CHECKPOINT_PATH.to_string();
    let mut poll_interval = DEFAULT_COLLECTOR_POLL_INTERVAL;
    let mut enable_invite_host = true;
    let mut by_name = "collector".to_string();
    let mut allowlisted: Vec<DeviceId> = Vec::new();
    let mut relay: Option<String> = None;
    let mut pkarr_relays: Vec<String> = Vec::new();

    if let Ok(env_allow) = std::env::var("RIFTPIPE_TELEMETRY_ALLOW_DEVICES") {
        match parse_allow_devices_env(&env_allow) {
            Ok(devs) => allowlisted.extend(devs),
            Err(e) => {
                eprintln!("[riftpipe] {e}");
                return 2;
            }
        }
    }

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stdout" => {
                if non_pg_sink.is_some() {
                    eprintln!("[riftpipe] conflicting sink flags: specify at most one of --stdout, --noop, --out, or --postgres");
                    return 2;
                }
                non_pg_sink = Some(SinkChoice::Stdout);
            }
            "--noop" => {
                if non_pg_sink.is_some() {
                    eprintln!("[riftpipe] conflicting sink flags: specify at most one of --stdout, --noop, --out, or --postgres");
                    return 2;
                }
                non_pg_sink = Some(SinkChoice::Noop);
            }
            "--postgres" => pg_enabled = true,
            "--auto-init" => auto_init = true,
            "--no-invite-host" => enable_invite_host = false,
            "--out" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --out requires a file path");
                    return 2;
                };
                if non_pg_sink.is_some() {
                    eprintln!("[riftpipe] conflicting sink flags: specify at most one of --stdout, --noop, --out, or --postgres");
                    return 2;
                }
                non_pg_sink = Some(SinkChoice::Ndjson(PathBuf::from(val)));
                i += 1;
            }
            "--postgres-url" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --postgres-url requires a connection URL");
                    return 2;
                };
                pg_url = Some(val.clone());
                pg_enabled = true;
                i += 1;
            }
            "--pg-schema" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --pg-schema requires a schema name");
                    return 2;
                };
                pg_schema = Some(val.clone());
                i += 1;
            }
            "--pg-table" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --pg-table requires a table name");
                    return 2;
                };
                pg_table = Some(val.clone());
                i += 1;
            }
            "--health-port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[riftpipe] --health-port requires a port number");
                    return 2;
                };
                match val.parse::<u16>() {
                    Ok(p) => health_port = Some(p),
                    Err(_) => {
                        eprintln!("[riftpipe] invalid --health-port {val:?}: expected u16 port");
                        return 2;
                    }
                }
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
                if !allowlisted.contains(&dev) {
                    allowlisted.push(dev);
                }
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

    if pg_enabled && non_pg_sink.is_some() {
        eprintln!(
            "[riftpipe] conflicting sink flags: --postgres/--postgres-url cannot be combined with --out, --stdout, or --noop"
        );
        return 2;
    }

    #[cfg(not(feature = "telemetry-postgres"))]
    if pg_enabled {
        let _ = (&pg_url, &pg_schema, &pg_table);
        eprintln!(
            "[riftpipe] --postgres/--postgres-url requires compiling with --features telemetry-postgres"
        );
        return 2;
    }

    #[cfg(feature = "telemetry-postgres")]
    let pg_cfg = if pg_enabled {
        let mut cfg = match pg_url.as_deref() {
            Some(url) => match PostgresTelemetryConfig::from_url(url) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[riftpipe] {e}");
                    return 2;
                }
            },
            None => match PostgresTelemetryConfig::from_env() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[riftpipe] {e}");
                    return 2;
                }
            },
        };
        cfg.schema = pg_schema.unwrap_or_else(|| DEFAULT_PG_SCHEMA.to_string());
        cfg.table = pg_table.unwrap_or_else(|| DEFAULT_PG_TABLE.to_string());
        if let Err(e) = cfg.validate() {
            eprintln!("[riftpipe] {e}");
            return 2;
        }
        Some(cfg)
    } else {
        None
    };

    let (discovery, iroh_net) = match build_net_config(relay.as_deref(), &pkarr_relays) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[riftpipe] {e}");
            return 2;
        }
    };

    if auto_init {
        match init_collector_dir_if_needed(&dir, false, None, Some(&by_name)) {
            Ok(outcome) => {
                eprintln!(
                    "[telemetry-collector] auto-init {} (board_fp={}, device_id={}, initialized_new={})",
                    outcome.dir.display(),
                    outcome.board_fp,
                    outcome.device_id,
                    outcome.initialized_new
                );
            }
            Err(e) => {
                eprintln!("[riftpipe] telemetry collector auto-init: {e}");
                return 1;
            }
        }
    }

    let mut cfg = TelemetryCollectorConfig::new(dir.clone(), discovery);
    cfg.iroh_net = iroh_net;
    cfg.checkpoint_rel_path = checkpoint;
    cfg.poll_interval = poll_interval;
    cfg.enable_invite_host = enable_invite_host;
    cfg.invite_by_name = by_name;
    cfg.allowlisted_devices = allowlisted;

    let sink: Box<dyn TelemetrySink> = {
        #[cfg(feature = "telemetry-postgres")]
        {
            if let Some(pg_cfg) = pg_cfg {
                match tokio::task::spawn_blocking(move || PostgresTelemetrySink::connect(pg_cfg))
                    .await
                {
                    Ok(Ok(pg_sink)) => Box::new(pg_sink),
                    Ok(Err(e)) => {
                        eprintln!("[riftpipe] telemetry collector postgres init: {e}");
                        return 1;
                    }
                    Err(e) => {
                        eprintln!("[riftpipe] telemetry collector postgres init task failed: {e}");
                        return 1;
                    }
                }
            } else {
                match non_pg_sink.unwrap_or(SinkChoice::Noop) {
                    SinkChoice::Noop => Box::new(NoopTelemetrySink),
                    SinkChoice::Stdout => Box::new(StdoutTelemetrySink),
                    SinkChoice::Ndjson(path) => Box::new(NdjsonFileSink::new(path)),
                }
            }
        }
        #[cfg(not(feature = "telemetry-postgres"))]
        {
            match non_pg_sink.unwrap_or(SinkChoice::Noop) {
                SinkChoice::Noop => Box::new(NoopTelemetrySink),
                SinkChoice::Stdout => Box::new(StdoutTelemetrySink),
                SinkChoice::Ndjson(path) => Box::new(NdjsonFileSink::new(path)),
            }
        }
    };

    let ready = Arc::new(AtomicBool::new(false));
    let handle = match TelemetryCollector::start(cfg, sink).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[riftpipe] telemetry collector run: {e}");
            return 1;
        }
    };

    let health_handle = if let Some(port) = health_port {
        let bind = SocketAddr::from(([0, 0, 0, 0], port));
        match spawn_collector_health_server(bind, handle.stats(), Arc::clone(&ready)).await {
            Ok((addr, hh)) => {
                eprintln!("[telemetry-collector] health probe listening on {addr}");
                Some(hh)
            }
            Err(e) => {
                eprintln!("[riftpipe] telemetry collector health server bind {bind}: {e}");
                let _ = handle.shutdown().await;
                return 1;
            }
        }
    } else {
        None
    };

    ready.store(true, Ordering::Release);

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

    wait_for_shutdown_signal().await;
    ready.store(false, Ordering::Release);
    eprintln!("[telemetry-collector] shutting down...");
    if let Some(t) = req_watcher {
        t.abort();
    }
    if let Some(hh) = health_handle {
        hh.shutdown().await;
    }
    if let Err(e) = handle.shutdown().await {
        eprintln!("[riftpipe] telemetry collector shutdown error: {e}");
        return 1;
    }
    0
}
