//! Pure output, progress, status, and peer formatters for `riftpipe share` / `join` / `shares` / `peers`.

use std::fmt::Write as _;
use std::path::PathBuf;

use riftpipe_core::sync::progress::SyncProgressSnapshot;
use riftpipe_core::sync::share_mode::ShareMode;
use riftpipe_core::sync::telemetry::ConnKind;
use serde::{Deserialize, Serialize};

use crate::sync::share_registry::{ShareRole, ShareTargetKind};

/// Output format for share and invite creation commands (`--format text|md|json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Text,
    Markdown,
    Json,
}

impl OutputFormat {
    /// Parse `"text"`, `"md"`, `"markdown"`, or `"json"` (case-insensitive).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "md" | "markdown" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown output format '{other}' (expected: text, md, json)"
            )),
        }
    }
}

/// Structured information rendered after starting a share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareOutputInfo {
    pub share_id: String,
    pub name: Option<String>,
    pub target_path: PathBuf,
    pub target_kind: ShareTargetKind,
    pub mode: ShareMode,
    pub state_dir: PathBuf,
    pub board_id: String,
    pub invite_link: String,
    pub invite_id: String,
    pub expires_at_ms: u64,
    pub ttl_ms: u64,
    pub max_uses: Option<u32>,
    pub auto_approve: bool,
    pub service_label: Option<String>,
    pub server_url: Option<String>,
    pub offline: bool,
    pub pickup_id: Option<String>,
}

fn format_uses(max_uses: Option<u32>) -> String {
    match max_uses {
        Some(1) => "1 use".to_string(),
        Some(n) => format!("{n} uses"),
        None => "unlimited".to_string(),
    }
}

fn format_approval(auto_approve: bool) -> &'static str {
    if auto_approve {
        "auto-approve"
    } else {
        "manual approval"
    }
}

fn join_command(invite_link: &str) -> String {
    format!("riftpipe join '{invite_link}'")
}

/// Format share creation details for terminal (`Text`), chat/paste (`Markdown`), or scripts (`Json`).
pub fn format_share_output(info: &ShareOutputInfo, fmt: OutputFormat) -> String {
    let cmd = join_command(&info.invite_link);
    let expires = format_duration_human(info.ttl_ms);
    let uses = format_uses(info.max_uses);
    let approval = format_approval(info.auto_approve);

    match fmt {
        OutputFormat::Text => {
            let mut out = String::new();
            let title = match &info.name {
                Some(n) if !n.is_empty() => format!("{} ({})", info.share_id, n),
                _ => info.share_id.clone(),
            };
            let _ = writeln!(out, "Share:    {title}");
            let _ = writeln!(
                out,
                "Target:   {} ({})",
                info.target_path.display(),
                info.target_kind
            );
            if info.offline {
                let _ = writeln!(out, "Mode:     {} (offline pickup)", info.mode);
            } else {
                let mode_desc = match info.mode {
                    ShareMode::Rw => "rw",
                    ShareMode::Ro => "ro (viewer)",
                    ShareMode::Drop => "drop (blind drop-box)",
                };
                let _ = writeln!(out, "Mode:     {mode_desc}");
            }
            if let Some(ref url) = info.server_url {
                let _ = writeln!(out, "Server:   {url}");
            }
            let _ = writeln!(out, "Expires:  {expires} ({uses}, {approval})");
            if let Some(ref svc) = info.service_label {
                let _ = writeln!(out, "Service:  {svc}");
            }
            let _ = writeln!(out, "Invite:   {}", info.invite_link);
            let _ = write!(out, "Join:     {cmd}");
            out
        }
        OutputFormat::Markdown => {
            let heading = match &info.name {
                Some(n) if !n.is_empty() => n.as_str(),
                _ => "Riftpipe Share",
            };
            let mut out = String::new();
            let _ = writeln!(out, "## {heading}");
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "- **Target**: `{}` ({})",
                info.target_path.display(),
                info.target_kind
            );
            if info.offline {
                let _ = writeln!(out, "- **Mode**: `{}` (offline pickup)", info.mode);
            } else {
                let mode_desc = match info.mode {
                    ShareMode::Rw => "`rw`",
                    ShareMode::Ro => "`ro` (viewer)",
                    ShareMode::Drop => "`drop` (blind drop-box)",
                };
                let _ = writeln!(out, "- **Mode**: {mode_desc}");
            }
            if let Some(ref url) = info.server_url {
                let _ = writeln!(out, "- **Server**: `{url}`");
            }
            let _ = writeln!(out, "- **Expires**: {expires}");
            let _ = writeln!(out, "- **Uses**: {uses} ({approval})");
            let _ = writeln!(out);
            let _ = writeln!(out, "```sh");
            let _ = writeln!(out, "{cmd}");
            let _ = writeln!(out, "```");
            let _ = writeln!(out);
            let _ = write!(
                out,
                "> Need `riftpipe`? Install with `brew install earv1/tap/riftpipe` or `curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh` ([releases](https://github.com/earv1/riftpipe-cli/releases))"
            );
            out
        }
        OutputFormat::Json => {
            let val = serde_json::json!({
                "shareId": info.share_id,
                "name": info.name,
                "target": info.target_path.to_string_lossy(),
                "targetKind": info.target_kind.as_str(),
                "mode": info.mode.as_str(),
                "stateDir": info.state_dir.to_string_lossy(),
                "boardId": info.board_id,
                "invite": info.invite_link,
                "inviteId": info.invite_id,
                "expiresAtMs": info.expires_at_ms,
                "ttlMs": info.ttl_ms,
                "maxUses": info.max_uses,
                "autoApprove": info.auto_approve,
                "joinCommand": cmd,
                "serviceLabel": info.service_label,
                "serverUrl": info.server_url,
                "offline": info.offline,
                "pickupId": info.pickup_id,
            });
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        }
    }
}

/// Format a newly minted invite link (`riftpipe invite add --format text|md|json`).
#[allow(clippy::too_many_arguments)]
pub fn format_invite_output(
    share_id: &str,
    invite_link: &str,
    invite_id: &str,
    expires_at_ms: u64,
    ttl_ms: u64,
    max_uses: Option<u32>,
    auto_approve: bool,
    fmt: OutputFormat,
) -> String {
    let cmd = join_command(invite_link);
    let expires = format_duration_human(ttl_ms);
    let uses = format_uses(max_uses);
    let approval = format_approval(auto_approve);

    match fmt {
        OutputFormat::Text => {
            let mut out = String::new();
            let _ = writeln!(out, "Share:    {share_id}");
            let _ = writeln!(out, "InviteId: {invite_id}");
            let _ = writeln!(out, "Expires:  {expires} ({uses}, {approval})");
            let _ = writeln!(out, "Invite:   {invite_link}");
            let _ = write!(out, "Join:     {cmd}");
            out
        }
        OutputFormat::Markdown => {
            let mut out = String::new();
            let _ = writeln!(out, "## Riftpipe Invite (`{share_id}`)");
            let _ = writeln!(out);
            let _ = writeln!(out, "- **Expires**: {expires}");
            let _ = writeln!(out, "- **Uses**: {uses} ({approval})");
            let _ = writeln!(out);
            let _ = writeln!(out, "```sh");
            let _ = writeln!(out, "{cmd}");
            let _ = writeln!(out, "```");
            let _ = writeln!(out);
            let _ = write!(
                out,
                "> Need `riftpipe`? Install with `brew install earv1/tap/riftpipe` or `curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh` ([releases](https://github.com/earv1/riftpipe-cli/releases))"
            );
            out
        }
        OutputFormat::Json => {
            let val = serde_json::json!({
                "shareId": share_id,
                "invite": invite_link,
                "inviteId": invite_id,
                "expiresAtMs": expires_at_ms,
                "ttlMs": ttl_ms,
                "maxUses": max_uses,
                "autoApprove": auto_approve,
                "joinCommand": cmd,
            });
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        }
    }
}

/// Render a millisecond duration in compact human-readable form (e.g. `45s`, `30m`, `72h`, `2d 12h`).
pub fn format_duration_human(ms: u64) -> String {
    let total_secs = ms / 1000;
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let total_mins = total_secs / 60;
    let rem_secs = total_secs % 60;
    if total_mins < 60 {
        return if rem_secs == 0 {
            format!("{total_mins}m")
        } else {
            format!("{total_mins}m {rem_secs}s")
        };
    }
    let total_hours = total_mins / 60;
    let rem_mins = total_mins % 60;
    if total_hours < 48 || (total_hours.is_multiple_of(24) && total_hours <= 72 && rem_mins == 0) {
        return if rem_mins == 0 {
            format!("{total_hours}h")
        } else {
            format!("{total_hours}h {rem_mins}m")
        };
    }
    let days = total_hours / 24;
    let rem_hours = total_hours % 24;
    if rem_hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d {rem_hours}h")
    }
}

/// Render a byte count using IEC units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else if b < TIB {
        format!("{:.1} GiB", b / GIB)
    } else {
        format!("{:.1} TiB", b / TIB)
    }
}

fn format_peer_routing(snap: &SyncProgressSnapshot) -> String {
    if snap.peers.is_empty() {
        return String::new();
    }
    let mut direct = 0usize;
    let mut relay = 0usize;
    for p in &snap.peers {
        match p.conn_kind {
            ConnKind::Direct => direct += 1,
            ConnKind::Relay => relay += 1,
            ConnKind::Unknown => {}
        }
    }
    match (direct, relay) {
        (d, 0) if d > 0 => " (direct)".to_string(),
        (0, r) if r > 0 => " (relay)".to_string(),
        (d, r) if d > 0 && r > 0 => format!(" ({d} direct, {r} relay)"),
        _ => String::new(),
    }
}

/// Render a single-line live sync status bar from a [`SyncProgressSnapshot`].
pub fn format_progress_line(snap: &SyncProgressSnapshot, label: &str) -> String {
    let peers = snap.peers.len();
    let routing = format_peer_routing(snap);
    let synced_files = snap.files_sent.saturating_add(snap.files_received);
    let sent = format_bytes_human(snap.bytes_sent);
    let recv = format_bytes_human(snap.bytes_received);

    let mut line = format!(
        "[{label}] peers={peers}{routing} synced={synced_files} ↑{sent} ↓{recv}"
    );

    if let Some(first) = snap.in_flight.first() {
        let pct = first
            .transferred_bytes
            .saturating_mul(100)
            .checked_div(first.total_bytes)
            .or_else(|| {
                u64::from(first.chunks_done)
                    .saturating_mul(100)
                    .checked_div(u64::from(first.chunks_total))
            })
            .unwrap_or(0)
            .min(100);
        let _ = write!(line, " | {} {pct}%", first.path);
        if snap.in_flight.len() > 1 {
            let _ = write!(line, " (+{} more)", snap.in_flight.len() - 1);
        }
    } else if snap.converged
        || (peers > 0 && snap.pending_inbound_blobs == 0 && snap.outbound_queued_bytes == 0)
    {
        line.push_str(" | converged");
    }

    line
}

/// Combined registry + live runtime status view for a share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareStatusView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub role: ShareRole,
    pub target_path: PathBuf,
    pub target_kind: ShareTargetKind,
    pub mode: String,
    pub state_dir: PathBuf,
    pub board_id: String,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u64>,
    pub peers_connected: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    pub active_invites: usize,
    pub service_installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

/// Format a list of shares as a compact table or JSON array.
pub fn format_shares_table(views: &[ShareStatusView], json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(views).unwrap_or_else(|_| "[]".to_string());
    }
    if views.is_empty() {
        return "No shares registered.".to_string();
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<16} {:<12} {:<6} {:<8} {:<5} {:<7} TARGET",
        "ID", "NAME", "ROLE", "STATE", "PEERS", "SERVICE"
    );
    for (idx, v) in views.iter().enumerate() {
        let name = v.name.as_deref().unwrap_or("-");
        let state = if v.running { "running" } else { "stopped" };
        let svc = if v.service_installed { "yes" } else { "no" };
        let _ = write!(
            out,
            "{:<16} {:<12} {:<6} {:<8} {:<5} {:<7} {}",
            v.id,
            name,
            v.role.as_str(),
            state,
            v.peers_connected,
            svc,
            v.target_path.display()
        );
        if idx + 1 < views.len() {
            out.push('\n');
        }
    }
    out
}

/// Format a single share's detailed status as key-value lines or JSON.
pub fn format_share_status(view: &ShareStatusView, json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(view).unwrap_or_else(|_| "{}".to_string());
    }
    let mut out = String::new();
    let _ = writeln!(out, "ID:        {}", view.id);
    if let Some(ref name) = view.name {
        let _ = writeln!(out, "Name:      {name}");
    }
    let _ = writeln!(out, "Role:      {}", view.role);
    let _ = writeln!(
        out,
        "Target:    {} ({})",
        view.target_path.display(),
        view.target_kind
    );
    let _ = writeln!(out, "Mode:      {}", view.mode);
    let _ = writeln!(out, "StateDir:  {}", view.state_dir.display());
    let _ = writeln!(out, "Board:     {}", view.board_id);
    let state_str = match (view.running, view.pid) {
        (true, Some(pid)) => format!("running (pid {pid})"),
        (true, None) => "running".to_string(),
        (false, _) => "stopped".to_string(),
    };
    let _ = writeln!(out, "Status:    {state_str}");
    let _ = writeln!(out, "Peers:     {}", view.peers_connected);
    if let Some(epoch) = view.epoch {
        let _ = writeln!(out, "Epoch:     {epoch}");
    }
    if view.role == ShareRole::Host {
        let _ = writeln!(out, "Invites:   {} active", view.active_invites);
    }
    if view.service_installed {
        let label = view.service_label.as_deref().unwrap_or("installed");
        let _ = writeln!(out, "Service:   {label}");
    } else {
        let _ = writeln!(out, "Service:   not installed");
    }
    if let Some(secs) = view.last_sync_secs {
        let _ = writeln!(out, "LastSync:  {secs}s ago");
    }
    if let Some(ref blocked) = view.blocked {
        let _ = writeln!(out, "Blocked:   {blocked}");
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Summary of an authorized peer device in a share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub device_id: String,
    pub role: String,
    pub founder: bool,
    pub me: bool,
}

/// Snapshot of a share's authorized membership for `riftpipe peers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeersSnapshot {
    pub share_id: String,
    pub epoch: u64,
    pub running: bool,
    pub members: Vec<PeerInfo>,
}

/// Format authorized peers as a table or JSON object.
pub fn format_peers_table(snap: &PeersSnapshot, json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(snap).unwrap_or_else(|_| "{}".to_string());
    }
    let mut out = String::new();
    let state = if snap.running { "running" } else { "stopped" };
    let _ = writeln!(
        out,
        "Share: {} (epoch {}, {state})",
        snap.share_id, snap.epoch
    );
    if snap.members.is_empty() {
        out.push_str("No authorized peers.");
        return out;
    }
    let _ = writeln!(out, "{:<64}  {:<8}  FLAGS", "DEVICE", "ROLE");
    for (idx, m) in snap.members.iter().enumerate() {
        let mut flags = Vec::new();
        if m.founder {
            flags.push("founder");
        }
        if m.me {
            flags.push("this device");
        }
        let flags_str = if flags.is_empty() {
            "-".to_string()
        } else {
            flags.join(", ")
        };
        let _ = write!(out, "{:<64}  {:<8}  {flags_str}", m.device_id, m.role);
        if idx + 1 < snap.members.len() {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::progress::{InFlightFile, PeerProgress, TransferDirection};

    fn sample_share_info() -> ShareOutputInfo {
        ShareOutputInfo {
            share_id: "0123456789abcdef".to_string(),
            name: Some("team-notes".to_string()),
            target_path: PathBuf::from("/tmp/notes"),
            target_kind: ShareTargetKind::Dir,
            mode: ShareMode::Rw,
            state_dir: PathBuf::from("/tmp/state/0123456789abcdef"),
            board_id: "aa".repeat(32),
            invite_link: "inv1.exampletokenpayload".to_string(),
            invite_id: "inv-001".to_string(),
            expires_at_ms: 1_700_259_200_000,
            ttl_ms: 72 * 60 * 60 * 1000,
            max_uses: Some(1),
            auto_approve: true,
            service_label: None,
            server_url: None,
            offline: false,
            pickup_id: None,
        }
    }

    #[test]
    fn output_format_parse_variants() {
        assert_eq!(OutputFormat::parse("text").unwrap(), OutputFormat::Text);
        assert_eq!(OutputFormat::parse("md").unwrap(), OutputFormat::Markdown);
        assert_eq!(
            OutputFormat::parse("MARKDOWN").unwrap(),
            OutputFormat::Markdown
        );
        assert_eq!(OutputFormat::parse("json").unwrap(), OutputFormat::Json);
        assert!(OutputFormat::parse("yaml").is_err());
    }

    #[test]
    fn format_share_output_text_markdown_and_json() {
        let info = sample_share_info();

        let text = format_share_output(&info, OutputFormat::Text);
        assert!(text.contains("inv1.exampletokenpayload"), "{text}");
        assert!(text.contains("72h"), "{text}");
        assert!(text.contains("1 use"), "{text}");
        assert!(text.contains("auto-approve"), "{text}");
        assert!(text.contains("riftpipe join 'inv1.exampletokenpayload'"), "{text}");

        let md = format_share_output(&info, OutputFormat::Markdown);
        assert!(md.starts_with("## team-notes"), "{md}");
        assert!(md.contains("```sh\nriftpipe join 'inv1.exampletokenpayload'\n```"), "{md}");
        assert!(md.contains("brew install earv1/tap/riftpipe"), "{md}");
        assert!(
            md.contains("curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh"),
            "{md}"
        );
        assert!(
            md.contains("https://github.com/earv1/riftpipe-cli/releases"),
            "{md}"
        );

        let json_str = format_share_output(&info, OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid json");
        assert_eq!(parsed["shareId"], "0123456789abcdef");
        assert_eq!(parsed["name"], "team-notes");
        assert_eq!(parsed["target"], "/tmp/notes");
        assert_eq!(parsed["targetKind"], "dir");
        assert_eq!(parsed["mode"], "rw");
        assert_eq!(parsed["stateDir"], "/tmp/state/0123456789abcdef");
        assert_eq!(parsed["boardId"], "aa".repeat(32));
        assert_eq!(parsed["invite"], "inv1.exampletokenpayload");
        assert_eq!(parsed["inviteId"], "inv-001");
        assert_eq!(parsed["expiresAtMs"], 1_700_259_200_000u64);
        assert_eq!(parsed["ttlMs"], 72 * 60 * 60 * 1000u64);
        assert_eq!(parsed["maxUses"], 1);
        assert_eq!(parsed["autoApprove"], true);
        assert_eq!(
            parsed["joinCommand"],
            "riftpipe join 'inv1.exampletokenpayload'"
        );
        assert!(parsed["serviceLabel"].is_null());
    }

    #[test]
    fn format_invite_output_variants() {
        let json_str = format_invite_output(
            "abc123",
            "inv1.xyz",
            "inv-9",
            2_000_000,
            1_800_000,
            None,
            false,
            OutputFormat::Json,
        );
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["shareId"], "abc123");
        assert_eq!(v["invite"], "inv1.xyz");
        assert!(v["maxUses"].is_null());
        assert_eq!(v["autoApprove"], false);

        let md = format_invite_output(
            "abc123",
            "inv1.xyz",
            "inv-9",
            2_000_000,
            1_800_000,
            Some(5),
            false,
            OutputFormat::Markdown,
        );
        assert!(md.contains("5 uses"), "{md}");
        assert!(md.contains("manual approval"), "{md}");
        assert!(md.contains("```sh\nriftpipe join 'inv1.xyz'\n```"), "{md}");
        assert!(md.contains("brew install earv1/tap/riftpipe"), "{md}");
        assert!(
            md.contains("curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh"),
            "{md}"
        );
        assert!(
            md.contains("https://github.com/earv1/riftpipe-cli/releases"),
            "{md}"
        );
    }

    #[test]
    fn human_duration_and_bytes() {
        assert_eq!(format_duration_human(45_000), "45s");
        assert_eq!(format_duration_human(30 * 60 * 1000), "30m");
        assert_eq!(format_duration_human(72 * 60 * 60 * 1000), "72h");
        assert_eq!(format_duration_human(60 * 60 * 60 * 1000), "2d 12h");

        assert_eq!(format_bytes_human(0), "0 B");
        assert_eq!(format_bytes_human(1536), "1.5 KiB");
        assert_eq!(format_bytes_human(12 * 1024 * 1024 + 307 * 1024), "12.3 MiB");
    }

    #[test]
    fn progress_line_shows_routing_inflight_and_converged() {
        let mut snap = SyncProgressSnapshot {
            files_sent: 1,
            files_received: 2,
            bytes_sent: 2048,
            bytes_received: 4096,
            peers: vec![PeerProgress {
                peer_id: [1u8; 32],
                conn_kind: ConnKind::Direct,
                bytes_sent: 2048,
                bytes_received: 4096,
                in_sync: false,
            }],
            in_flight: vec![InFlightFile {
                path: "video.mp4".to_string(),
                direction: TransferDirection::Receiving,
                total_bytes: 1000,
                transferred_bytes: 400,
                chunks_done: 4,
                chunks_total: 10,
            }],
            converged: false,
            ..SyncProgressSnapshot::default()
        };

        let active = format_progress_line(&snap, "notes");
        assert!(active.contains("[notes]"), "{active}");
        assert!(active.contains("peers=1 (direct)"), "{active}");
        assert!(active.contains("synced=3"), "{active}");
        assert!(active.contains("video.mp4 40%"), "{active}");
        assert!(!active.contains("converged"), "{active}");

        snap.in_flight.clear();
        snap.peers.push(PeerProgress {
            peer_id: [2u8; 32],
            conn_kind: ConnKind::Relay,
            bytes_sent: 0,
            bytes_received: 0,
            in_sync: true,
        });
        snap.converged = true;

        let done = format_progress_line(&snap, "notes");
        assert!(done.contains("peers=2 (1 direct, 1 relay)"), "{done}");
        assert!(done.contains("| converged"), "{done}");
    }

    #[test]
    fn shares_table_status_and_peers_table_text_and_json() {
        let view = ShareStatusView {
            id: "abcd1234".to_string(),
            name: Some("docs".to_string()),
            role: ShareRole::Host,
            target_path: PathBuf::from("/tmp/docs"),
            target_kind: ShareTargetKind::Dir,
            mode: "rw".to_string(),
            state_dir: PathBuf::from("/tmp/state/abcd1234"),
            board_id: "cc".repeat(32),
            running: true,
            pid: Some(4242),
            peers_connected: 2,
            epoch: Some(3),
            active_invites: 1,
            service_installed: true,
            service_label: Some("dev.riftpipe.share.abcd1234".to_string()),
            last_sync_secs: Some(5),
            blocked: None,
        };

        let table = format_shares_table(std::slice::from_ref(&view), false);
        assert!(table.contains("abcd1234"), "{table}");
        assert!(table.contains("running"), "{table}");
        assert!(table.contains("/tmp/docs"), "{table}");

        let table_json = format_shares_table(std::slice::from_ref(&view), true);
        let arr: serde_json::Value = serde_json::from_str(&table_json).unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 1);
        assert_eq!(arr[0]["id"], "abcd1234");

        let status = format_share_status(&view, false);
        assert!(status.contains("running (pid 4242)"), "{status}");
        assert!(status.contains("1 active"), "{status}");
        assert!(status.contains("dev.riftpipe.share.abcd1234"), "{status}");

        let status_json = format_share_status(&view, true);
        let obj: serde_json::Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(obj["pid"], 4242);

        let peers = PeersSnapshot {
            share_id: "abcd1234".to_string(),
            epoch: 3,
            running: true,
            members: vec![PeerInfo {
                device_id: "dd".repeat(32),
                role: "admin".to_string(),
                founder: true,
                me: true,
            }],
        };

        let peers_text = format_peers_table(&peers, false);
        assert!(peers_text.contains("epoch 3, running"), "{peers_text}");
        assert!(peers_text.contains(&"dd".repeat(32)), "{peers_text}");
        assert!(peers_text.contains("founder, this device"), "{peers_text}");

        let peers_json = format_peers_table(&peers, true);
        let pj: serde_json::Value = serde_json::from_str(&peers_json).unwrap();
        assert_eq!(pj["share_id"], "abcd1234");
        assert_eq!(pj["members"][0]["founder"], true);
    }
}
