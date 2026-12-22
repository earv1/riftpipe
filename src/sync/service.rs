//! Background user service renderer and lifecycle manager (`launchd` on macOS,
//! `systemd --user` on Linux).
//!
//! Both renderers and path helpers are compiled unconditionally so they are
//! unit-tested on all platforms. Only `install_and_start_service` and
//! `stop_and_remove_service` shell out to platform service managers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Platform-independent specification for a background share service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    pub share_id: String,
    pub description: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub log_dir: PathBuf,
    pub env: Vec<(String, String)>,
}

/// Metadata returned after installing and starting a background user service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledService {
    pub label: String,
    pub unit_path: PathBuf,
    pub log_path: PathBuf,
}

/// Sanitize an arbitrary `share_id` into a safe service identifier component:
/// lowercase ASCII `[a-z0-9_-]`, replacing any other character with `-`,
/// collapsing consecutive `-`, trimming leading/trailing `-`, capped at 48 chars,
/// falling back to `"default"` if empty.
pub fn sanitize_service_id(share_id: &str) -> String {
    let mut out = String::with_capacity(share_id.len().min(48));
    let mut prev_dash = false;
    for ch in share_id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let capped = if trimmed.len() > 48 {
        trimmed[..48].trim_end_matches('-')
    } else {
        trimmed
    };
    if capped.is_empty() {
        "default".to_string()
    } else {
        capped.to_string()
    }
}

/// macOS `launchd` agent label for `share_id`.
pub fn launchd_label(share_id: &str) -> String {
    format!("dev.riftpipe.share.{}", sanitize_service_id(share_id))
}

/// Linux `systemd --user` unit name for `share_id`.
pub fn systemd_unit_name(share_id: &str) -> String {
    format!("riftpipe-share-{}.service", sanitize_service_id(share_id))
}

/// Path to the macOS user LaunchAgent `.plist` file under `home`.
pub fn launchd_plist_path(home: &Path, share_id: &str) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", launchd_label(share_id)))
}

/// Path to the Linux `systemd --user` unit file under `xdg_config_home`.
pub fn systemd_unit_path(xdg_config_home: &Path, share_id: &str) -> PathBuf {
    xdg_config_home
        .join("systemd")
        .join("user")
        .join(systemd_unit_name(share_id))
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Quote a single argument or environment assignment for systemd INI files,
/// escaping `\`, `"`, newlines, and `%` specifiers (`%%`).
fn systemd_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn systemd_escape_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%%"),
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a macOS `launchd` user agent `.plist` XML document for `spec`.
pub fn render_launchd_plist(spec: &ServiceSpec) -> String {
    let label = launchd_label(&spec.share_id);
    let out_log = spec.log_dir.join("service.out.log");
    let err_log = spec.log_dir.join("service.err.log");

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    xml.push_str("<plist version=\"1.0\">\n");
    xml.push_str("<dict>\n");
    let _ = writeln!(xml, "  <key>Label</key>");
    let _ = writeln!(xml, "  <string>{}</string>", xml_escape(&label));

    let _ = writeln!(xml, "  <key>ProgramArguments</key>");
    let _ = writeln!(xml, "  <array>");
    let _ = writeln!(
        xml,
        "    <string>{}</string>",
        xml_escape(&spec.executable.to_string_lossy())
    );
    for arg in &spec.args {
        let _ = writeln!(xml, "    <string>{}</string>", xml_escape(arg));
    }
    let _ = writeln!(xml, "  </array>");

    let _ = writeln!(xml, "  <key>WorkingDirectory</key>");
    let _ = writeln!(
        xml,
        "  <string>{}</string>",
        xml_escape(&spec.working_dir.to_string_lossy())
    );

    let _ = writeln!(xml, "  <key>RunAtLoad</key>");
    let _ = writeln!(xml, "  <true/>");

    let _ = writeln!(xml, "  <key>KeepAlive</key>");
    let _ = writeln!(xml, "  <dict>");
    let _ = writeln!(xml, "    <key>SuccessfulExit</key>");
    let _ = writeln!(xml, "    <false/>");
    let _ = writeln!(xml, "  </dict>");

    let _ = writeln!(xml, "  <key>StandardOutPath</key>");
    let _ = writeln!(
        xml,
        "  <string>{}</string>",
        xml_escape(&out_log.to_string_lossy())
    );
    let _ = writeln!(xml, "  <key>StandardErrorPath</key>");
    let _ = writeln!(
        xml,
        "  <string>{}</string>",
        xml_escape(&err_log.to_string_lossy())
    );

    if !spec.env.is_empty() {
        let _ = writeln!(xml, "  <key>EnvironmentVariables</key>");
        let _ = writeln!(xml, "  <dict>");
        for (k, v) in &spec.env {
            let _ = writeln!(xml, "    <key>{}</key>", xml_escape(k));
            let _ = writeln!(xml, "    <string>{}</string>", xml_escape(v));
        }
        let _ = writeln!(xml, "  </dict>");
    }

    xml.push_str("</dict>\n");
    xml.push_str("</plist>\n");
    xml
}

/// Render a Linux `systemd --user` `.service` unit file for `spec`.
pub fn render_systemd_unit(spec: &ServiceSpec) -> String {
    let mut exec_parts = Vec::with_capacity(1 + spec.args.len());
    exec_parts.push(systemd_quote(&spec.executable.to_string_lossy()));
    for arg in &spec.args {
        exec_parts.push(systemd_quote(arg));
    }

    let mut unit = String::new();
    unit.push_str("[Unit]\n");
    let _ = writeln!(unit, "Description={}", systemd_escape_value(&spec.description));
    unit.push_str("After=network-online.target\n\n");

    unit.push_str("[Service]\n");
    unit.push_str("Type=simple\n");
    let _ = writeln!(unit, "ExecStart={}", exec_parts.join(" "));
    let _ = writeln!(
        unit,
        "WorkingDirectory={}",
        systemd_escape_value(&spec.working_dir.to_string_lossy())
    );
    unit.push_str("Restart=on-failure\n");
    unit.push_str("RestartSec=5\n");
    for (k, v) in &spec.env {
        let _ = writeln!(unit, "Environment={}", systemd_quote(&format!("{k}={v}")));
    }
    unit.push('\n');

    unit.push_str("[Install]\n");
    unit.push_str("WantedBy=default.target\n");
    unit
}

/// Install and start a background user service for `spec`.
pub fn install_and_start_service(spec: &ServiceSpec) -> Result<InstalledService, String> {
    #[cfg(target_os = "macos")]
    {
        install_launchd_service(spec)
    }
    #[cfg(target_os = "linux")]
    {
        install_systemd_service(spec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = spec;
        Err("background --service mode is only supported on macOS (launchd) and Linux (systemd --user)".to_string())
    }
}

/// Stop and remove an installed background user service for `share_id`.
///
/// Returns `Ok(true)` if a service file existed and was removed, `Ok(false)` if none was installed.
pub fn stop_and_remove_service(share_id: &str) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        remove_launchd_service(share_id)
    }
    #[cfg(target_os = "linux")]
    {
        remove_systemd_service(share_id)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = share_id;
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
fn current_uid() -> Result<String, String> {
    let out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("failed to run `id -u`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`id -u` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid.is_empty() {
        return Err("`id -u` returned empty output".to_string());
    }
    Ok(uid)
}

#[cfg(target_os = "macos")]
fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())
}

/// Write a service definition file (launchd `.plist` or systemd `.service`) with owner-only
/// `0o600` permissions on Unix, tightening permissions even if the target file already existed.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn write_service_file(path: &Path, contents: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        file.write_all(contents.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
}


#[cfg(target_os = "macos")]
fn install_launchd_service(spec: &ServiceSpec) -> Result<InstalledService, String> {
    let home = home_dir()?;
    let label = launchd_label(&spec.share_id);
    let plist_path = launchd_plist_path(&home, &spec.share_id);
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::create_dir_all(&spec.log_dir)
        .map_err(|e| format!("create {}: {e}", spec.log_dir.display()))?;

    let plist = render_launchd_plist(spec);
    write_service_file(&plist_path, &plist)?;

    let uid = current_uid()?;
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{label}");

    // Unload any previous instance (ignore errors when not currently loaded).
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &target])
        .output();

    let out = std::process::Command::new("launchctl")
        .arg("bootstrap")
        .arg(&domain)
        .arg(&plist_path)
        .output()
        .map_err(|e| format!("failed to run `launchctl bootstrap`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`launchctl bootstrap` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    Ok(InstalledService {
        label,
        unit_path: plist_path,
        log_path: spec.log_dir.join("service.err.log"),
    })
}

#[cfg(target_os = "macos")]
fn remove_launchd_service(share_id: &str) -> Result<bool, String> {
    let home = home_dir()?;
    let label = launchd_label(share_id);
    let plist_path = launchd_plist_path(&home, share_id);
    if !plist_path.exists() {
        return Ok(false);
    }
    let uid = current_uid()?;
    let target = format!("gui/{uid}/{label}");
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &target])
        .output();
    std::fs::remove_file(&plist_path)
        .map_err(|e| format!("remove {}: {e}", plist_path.display()))?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn xdg_config_home() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg));
        }
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_string())
}

#[cfg(target_os = "linux")]
fn install_systemd_service(spec: &ServiceSpec) -> Result<InstalledService, String> {
    let config_home = xdg_config_home()?;
    let unit_name = systemd_unit_name(&spec.share_id);
    let unit_path = systemd_unit_path(&config_home, &spec.share_id);
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::create_dir_all(&spec.log_dir)
        .map_err(|e| format!("create {}: {e}", spec.log_dir.display()))?;

    let unit = render_systemd_unit(spec);
    write_service_file(&unit_path, &unit)?;

    let reload = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output()
        .map_err(|e| format!("failed to run `systemctl --user daemon-reload`: {e}"))?;
    if !reload.status.success() {
        return Err(format!(
            "`systemctl --user daemon-reload` failed: {}",
            String::from_utf8_lossy(&reload.stderr).trim()
        ));
    }

    let enable = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--now", &unit_name])
        .output()
        .map_err(|e| format!("failed to run `systemctl --user enable --now`: {e}"))?;
    if !enable.status.success() {
        return Err(format!(
            "`systemctl --user enable --now {unit_name}` failed: {}",
            String::from_utf8_lossy(&enable.stderr).trim()
        ));
    }

    Ok(InstalledService {
        label: unit_name,
        unit_path,
        log_path: spec.log_dir.join("service.err.log"),
    })
}

#[cfg(target_os = "linux")]
fn remove_systemd_service(share_id: &str) -> Result<bool, String> {
    let config_home = xdg_config_home()?;
    let unit_name = systemd_unit_name(share_id);
    let unit_path = systemd_unit_path(&config_home, share_id);
    if !unit_path.exists() {
        return Ok(false);
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", &unit_name])
        .output();
    std::fs::remove_file(&unit_path)
        .map_err(|e| format!("remove {}: {e}", unit_path.display()))?;
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> ServiceSpec {
        ServiceSpec {
            share_id: "My Share/2026".to_string(),
            description: "Riftpipe share 100% <live> & fast".to_string(),
            executable: PathBuf::from("/usr/local/bin/rift pipe"),
            args: vec![
                "share".to_string(),
                "/tmp/a & b/notes \"1\" 50%".to_string(),
                "--state-dir".to_string(),
                "/tmp/state<1>".to_string(),
            ],
            working_dir: PathBuf::from("/tmp/work dir/100%"),
            log_dir: PathBuf::from("/tmp/logs & traces"),
            env: vec![
                ("RIFTPIPE_CONFIG_DIR".to_string(), "/tmp/cfg \"a\" %i".to_string()),
                ("TAG".to_string(), "x<y>&z'w".to_string()),
            ],
        }
    }

    #[test]
    fn sanitize_service_id_handles_edge_cases() {
        assert_eq!(sanitize_service_id("abc123_def"), "abc123_def");
        assert_eq!(sanitize_service_id("  My Share/2026!!  "), "my-share-2026");
        assert_eq!(sanitize_service_id("a---b///c"), "a-b-c");
        assert_eq!(sanitize_service_id("///...   "), "default");
        assert_eq!(sanitize_service_id(""), "default");

        let long = "a".repeat(80);
        assert_eq!(sanitize_service_id(&long).len(), 48);

        let dash_at_boundary = format!("{}-{}", "a".repeat(47), "b".repeat(10));
        assert_eq!(sanitize_service_id(&dash_at_boundary), "a".repeat(47));
    }

    #[test]
    fn labels_and_paths_are_exact() {
        assert_eq!(launchd_label("notes/v1"), "dev.riftpipe.share.notes-v1");
        assert_eq!(
            systemd_unit_name("notes/v1"),
            "riftpipe-share-notes-v1.service"
        );
        assert_eq!(
            launchd_plist_path(Path::new("/Users/alice"), "notes/v1"),
            PathBuf::from("/Users/alice/Library/LaunchAgents/dev.riftpipe.share.notes-v1.plist")
        );
        assert_eq!(
            systemd_unit_path(Path::new("/home/alice/.config"), "notes/v1"),
            PathBuf::from("/home/alice/.config/systemd/user/riftpipe-share-notes-v1.service")
        );
    }

    #[test]
    fn render_launchd_plist_escapes_xml_and_sets_keepalive() {
        let plist = render_launchd_plist(&sample_spec());
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(plist.contains("<!DOCTYPE plist"));
        assert!(plist.contains("<key>Label</key>\n  <string>dev.riftpipe.share.my-share-2026</string>"));
        assert!(plist.contains("<key>ProgramArguments</key>"));
        assert!(plist.contains("<string>/usr/local/bin/rift pipe</string>"));
        assert!(plist.contains("<string>/tmp/a &amp; b/notes &quot;1&quot; 50%</string>"));
        assert!(plist.contains("<string>/tmp/state&lt;1&gt;</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(plist.contains(
            "<key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>"
        ));
        assert!(plist.contains("<string>/tmp/logs &amp; traces/service.out.log</string>"));
        assert!(plist.contains("<string>/tmp/logs &amp; traces/service.err.log</string>"));
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<string>x&lt;y&gt;&amp;z&apos;w</string>"));
        assert!(plist.ends_with("</plist>\n"));
    }

    #[test]
    fn render_systemd_unit_quotes_args_and_escapes_percent() {
        let unit = render_systemd_unit(&sample_spec());
        assert!(unit.contains("[Unit]\n"));
        assert!(unit.contains("Description=Riftpipe share 100%% <live> & fast\n"));
        assert!(unit.contains("After=network-online.target\n"));
        assert!(unit.contains("[Service]\n"));
        assert!(unit.contains("Type=simple\n"));
        assert!(unit.contains(
            "ExecStart=\"/usr/local/bin/rift pipe\" \"share\" \"/tmp/a & b/notes \\\"1\\\" 50%%\" \"--state-dir\" \"/tmp/state<1>\"\n"
        ));
        assert!(unit.contains("WorkingDirectory=/tmp/work dir/100%%\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartSec=5\n"));
        assert!(unit.contains("Environment=\"RIFTPIPE_CONFIG_DIR=/tmp/cfg \\\"a\\\" %%i\"\n"));
        assert!(unit.contains("Environment=\"TAG=x<y>&z'w\"\n"));
        assert!(unit.contains("[Install]\nWantedBy=default.target\n"));
    }

    #[cfg(unix)]
    #[test]
    fn write_service_file_enforces_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "riftpipe-service-mode-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.service");

        write_service_file(&path, "first").unwrap();
        let mode1 = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode1, 0o600, "new service file must have mode 0o600, got {mode1:o}");

        // Loosen permissions to 0o644 and ensure rewrite tightens back to 0o600.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_service_file(&path, "second").unwrap();
        let mode2 = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode2, 0o600, "existing service file must be tightened to 0o600, got {mode2:o}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
