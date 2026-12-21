//! Device-local user configuration (`~/.config/riftpipe/config.toml`) and
//! server URL / token resolution with environment and CLI overrides.
//!
//! Machine-local only (never synced). Path resolution honors `$RIFTPIPE_CONFIG_DIR`,
//! then `$XDG_CONFIG_HOME/riftpipe`, then `$HOME/.config/riftpipe` via
//! [`crate::security::secrets::default_config_dir`].

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use riftpipe_core::security::identity::validate_server_url;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::security::secrets;

/// Filename of the device-local user configuration under the config directory.
pub const USER_CONFIG_FILE: &str = "config.toml";

/// Environment variable overriding `[server].url`.
pub const ENV_SERVER_URL: &str = "RIFTPIPE_SERVER";

/// Environment variable overriding `[server].token`.
pub const ENV_SERVER_TOKEN: &str = "RIFTPIPE_SERVER_TOKEN";

/// Legacy environment variable fallback for `[server].token`.
pub const ENV_LEGACY_ADMIN_TOKEN: &str = "SERVER_ADMIN_TOKEN";

/// Environment variable overriding `[server].allow_dev_urls`.
pub const ENV_ALLOW_DEV_SERVER_URLS: &str = "RIFTPIPE_ALLOW_DEV_SERVER_URLS";

const MAX_USER_CONFIG_BYTES: usize = 64 * 1024;
const USER_CONFIG_HEADER: &str =
    "# riftpipe user configuration — this device only, never synced.\n";

/// Path to the device-local user configuration (`<config_dir>/config.toml`).
///
/// Honors `$RIFTPIPE_CONFIG_DIR`, then `$XDG_CONFIG_HOME/riftpipe`, then `$HOME/.config/riftpipe`.
pub fn user_config_path() -> PathBuf {
    secrets::default_config_dir().join(USER_CONFIG_FILE)
}

/// Top-level user configuration loaded from `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default)]
    pub server: ServerUserConfig,
}

/// `[server]` section of `config.toml`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerUserConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional server deposit/admin token. Supports `rpsealed1:...` sealed values via
    /// [`crate::security::secrets::unseal`] as well as plaintext (file must be `0600` on Unix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default)]
    pub allow_dev_urls: bool,
}

impl fmt::Debug for ServerUserConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_display = self.token.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ServerUserConfig")
            .field("url", &self.url)
            .field("token", &token_display)
            .field("allow_dev_urls", &self.allow_dev_urls)
            .finish()
    }
}

/// Load `<config_dir>/config.toml`. Returns [`UserConfig::default`] when absent.
pub fn load_user_config() -> Result<UserConfig, String> {
    load_user_config_from(&user_config_path())
}

/// Load user configuration from an explicit path. Returns [`UserConfig::default`] when absent.
pub fn load_user_config_from(path: &Path) -> Result<UserConfig, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(UserConfig::default()),
        Err(e) => return Err(format!("failed to open {}: {e}", path.display())),
    };

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        file.metadata()
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?
            .permissions()
            .mode()
    };

    let mut bytes = Vec::new();
    file.take((MAX_USER_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if bytes.len() > MAX_USER_CONFIG_BYTES {
        return Err(format!(
            "{} exceeds maximum allowed size of {} bytes",
            path.display(),
            MAX_USER_CONFIG_BYTES
        ));
    }

    let text = String::from_utf8(bytes)
        .map_err(|e| format!("{} is not valid UTF-8: {e}", path.display()))?;

    let cfg: UserConfig = toml::from_str(&text).map_err(|e| match e.span() {
        Some(span) => {
            let offset = span.start.min(text.len());
            let line = text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
            format!("invalid {} at line {line}", path.display())
        }
        None => format!("invalid {}", path.display()),
    })?;

    #[cfg(unix)]
    if let Some(ref token) = cfg.server.token {
        let trimmed = token.trim();
        if !trimmed.is_empty() && !trimmed.starts_with(secrets::SEALED_PREFIX) && (mode & 0o077 != 0)
        {
            return Err(format!(
                "refusing to read plaintext server.token from {}: permissions are too open (run `chmod 600` or seal with keystore)",
                path.display()
            ));
        }
    }

    Ok(cfg)
}

/// Atomically write user configuration to `path` with `0o600` permissions on Unix.
pub fn save_user_config_to(path: &Path, cfg: &UserConfig) -> Result<(), String> {
    let body = toml::to_string(cfg)
        .map_err(|e| format!("failed to serialize user config: {e}"))?;
    atomic_write_private(path, &format!("{USER_CONFIG_HEADER}{body}"))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// Resolve whether dev/loopback server URLs are permitted.
///
/// `env_val` (`1`/`true`/`yes` or `0`/`false`/`no`, case-insensitive) overrides
/// `cfg.server.allow_dev_urls`; unset or unrecognized values fall back to `cfg`.
pub fn resolve_allow_dev_urls(env_val: Option<&str>, cfg: &UserConfig) -> bool {
    let Some(raw) = env_val else {
        return cfg.server.allow_dev_urls;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => true,
        "0" | "false" | "no" => false,
        _ => cfg.server.allow_dev_urls,
    }
}

/// Convenience wrapper reading [`ENV_ALLOW_DEV_SERVER_URLS`] from the process environment.
pub fn resolve_allow_dev_urls_from_env(cfg: &UserConfig) -> bool {
    let env_val = std::env::var(ENV_ALLOW_DEV_SERVER_URLS).ok();
    resolve_allow_dev_urls(env_val.as_deref(), cfg)
}

/// Resolve the server base URL using precedence: CLI `--server` > `RIFTPIPE_SERVER` > `config.toml`.
///
/// `--no-server` suppresses env and config values and conflicts with an explicit `--server`.
/// Trailing `/` characters are stripped and the normalized URL is validated via
/// [`riftpipe_core::security::identity::validate_server_url`].
pub fn resolve_server_url(
    cli_flag: Option<&str>,
    no_server: bool,
    env_val: Option<&str>,
    cfg: &UserConfig,
    allow_dev: bool,
) -> Result<Option<String>, String> {
    if no_server && cli_flag.is_some() {
        return Err("cannot combine --server with --no-server".to_string());
    }
    if no_server {
        return Ok(None);
    }

    let selected = [cli_flag, env_val, cfg.server.url.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());

    let Some(raw) = selected else {
        return Ok(None);
    };

    let normalized = raw.trim_end_matches('/');
    if !validate_server_url(normalized, allow_dev) {
        if normalized.starts_with("http://") {
            if !allow_dev {
                return Err(format!(
                    "insecure server URL {normalized:?}: plaintext http:// is only allowed for loopback in dev mode (set {ENV_ALLOW_DEV_SERVER_URLS}=1 or server.allow_dev_urls = true)"
                ));
            }
            return Err(format!(
                "invalid server URL {normalized:?}: plaintext http:// is only allowed for localhost/loopback even in dev mode"
            ));
        }
        if !allow_dev {
            return Err(format!(
                "invalid or disallowed server URL {normalized:?}: must be a valid public https:// URL (for local/dev servers, set {ENV_ALLOW_DEV_SERVER_URLS}=1 or server.allow_dev_urls = true)"
            ));
        }
        return Err(format!(
            "invalid server URL {normalized:?}: must be a valid https:// URL (or http://localhost/127.0.0.1/[::1] in dev mode)"
        ));
    }

    Ok(Some(normalized.to_string()))
}

/// Convenience wrapper reading [`ENV_SERVER_URL`] from the process environment.
pub fn resolve_server_url_from_env(
    cli_flag: Option<&str>,
    no_server: bool,
    cfg: &UserConfig,
    allow_dev: bool,
) -> Result<Option<String>, String> {
    let env_val = std::env::var(ENV_SERVER_URL).ok();
    resolve_server_url(cli_flag, no_server, env_val.as_deref(), cfg, allow_dev)
}

/// Resolve the server token using precedence:
/// CLI `--server-token` > `RIFTPIPE_SERVER_TOKEN` > `SERVER_ADMIN_TOKEN` > `config.toml`.
///
/// Sealed `rpsealed1:` values are unsealed via [`crate::security::secrets::unseal`].
/// Empty or whitespace-only values are treated as `None`.
pub fn resolve_server_token(
    cli_flag: Option<&str>,
    env_token: Option<&str>,
    legacy_env_token: Option<&str>,
    cfg: &UserConfig,
) -> Result<Option<Zeroizing<String>>, String> {
    let selected = [
        cli_flag,
        env_token,
        legacy_env_token,
        cfg.server.token.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty());

    let Some(raw) = selected else {
        return Ok(None);
    };

    if raw.starts_with(secrets::SEALED_PREFIX) {
        let plain_bytes = Zeroizing::new(
            secrets::unseal(raw).map_err(|e| format!("failed to unseal server token: {e}"))?,
        );
        let plain = std::str::from_utf8(&plain_bytes)
            .map_err(|e| format!("unsealed server token is not valid UTF-8: {e}"))?;
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        return Ok(Some(Zeroizing::new(trimmed.to_string())));
    }

    Ok(Some(Zeroizing::new(raw.to_string())))
}

/// Convenience wrapper reading [`ENV_SERVER_TOKEN`] and [`ENV_LEGACY_ADMIN_TOKEN`]
/// from the process environment.
pub fn resolve_server_token_from_env(
    cli_flag: Option<&str>,
    cfg: &UserConfig,
) -> Result<Option<Zeroizing<String>>, String> {
    let env_token = std::env::var(ENV_SERVER_TOKEN).ok();
    let legacy_env_token = std::env::var(ENV_LEGACY_ADMIN_TOKEN).ok();
    resolve_server_token(
        cli_flag,
        env_token.as_deref(),
        legacy_env_token.as_deref(),
        cfg,
    )
}

fn ensure_private_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    Ok(())
}

fn atomic_write_private(path: &Path, text: &str) -> io::Result<()> {
    ensure_private_parent(path)?;

    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{}.tmp", std::process::id(), rand::random::<u64>()));
    let tmp_path = PathBuf::from(tmp_os);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
        root: PathBuf,
    }

    impl TestEnv {
        fn new(label: &str) -> Self {
            let guard = crate::TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir().join(format!(
                "riftpipe-user-cfg-{label}-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let prev = [
                "RIFTPIPE_CONFIG_DIR",
                "RIFTPIPE_KEYSTORE",
                ENV_SERVER_URL,
                ENV_SERVER_TOKEN,
                ENV_LEGACY_ADMIN_TOKEN,
                ENV_ALLOW_DEV_SERVER_URLS,
            ]
            .into_iter()
            .map(|k| (k, std::env::var_os(k)))
            .collect();
            std::env::set_var("RIFTPIPE_CONFIG_DIR", root.join("config"));
            std::env::set_var("RIFTPIPE_KEYSTORE", "file");
            std::env::remove_var(ENV_SERVER_URL);
            std::env::remove_var(ENV_SERVER_TOKEN);
            std::env::remove_var(ENV_LEGACY_ADMIN_TOKEN);
            std::env::remove_var(ENV_ALLOW_DEV_SERVER_URLS);
            secrets::reset_cache();
            Self {
                _guard: guard,
                prev,
                root,
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for (k, v) in &self.prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            secrets::reset_cache();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn missing_config_returns_default() {
        let env = TestEnv::new("missing");
        assert_eq!(user_config_path(), env.root.join("config").join(USER_CONFIG_FILE));
        let cfg = load_user_config().expect("missing config should return default");
        assert_eq!(cfg, UserConfig::default());
    }

    #[test]
    fn save_and_load_roundtrip_sets_0600_and_redacts_debug() {
        let _env = TestEnv::new("roundtrip");
        let path = user_config_path();
        let secret = "super-secret-admin-token-42";
        let cfg = UserConfig {
            server: ServerUserConfig {
                url: Some("https://sync.example.com".to_string()),
                token: Some(secret.to_string()),
                allow_dev_urls: true,
            },
        };

        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("[REDACTED]"), "Debug must show [REDACTED]: {dbg}");
        assert!(!dbg.contains(secret), "Debug must never leak secret token: {dbg}");

        save_user_config_to(&path, &cfg).expect("save config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_user_config().expect("load saved config");
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn oversized_config_is_rejected() {
        let env = TestEnv::new("oversized");
        let path = env.root.join("big.toml");
        let huge = "#".repeat(MAX_USER_CONFIG_BYTES + 1);
        std::fs::write(&path, huge).unwrap();
        let err = load_user_config_from(&path).unwrap_err();
        assert!(err.contains("exceeds maximum allowed size"), "unexpected error: {err}");
    }

    #[test]
    fn invalid_toml_returns_error() {
        let env = TestEnv::new("bad-toml");
        let path = env.root.join("bad.toml");
        std::fs::write(&path, "[server\nurl = \"https://example.com\"\n").unwrap();
        let err = load_user_config_from(&path).unwrap_err();
        assert!(err.contains("invalid"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn unix_plaintext_token_permissions_enforced() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::new("perms");
        let path = env.root.join("config.toml");
        std::fs::write(
            &path,
            "[server]\nurl = \"https://sync.example.com\"\ntoken = \"plain-secret\"\n",
        )
        .unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_user_config_from(&path).unwrap_err();
        assert!(
            err.contains("permissions are too open"),
            "0o644 plaintext token must be rejected: {err}"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = load_user_config_from(&path).expect("0o600 plaintext token should load");
        assert_eq!(cfg.server.token.as_deref(), Some("plain-secret"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_sealed_token_allowed_with_0644_and_unseals() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::new("sealed-perms");
        let sealed = secrets::seal(b"sealed-secret-token").expect("seal token");
        assert!(sealed.starts_with(secrets::SEALED_PREFIX));

        let path = env.root.join("config.toml");
        std::fs::write(&path, format!("[server]\ntoken = \"{sealed}\"\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let cfg = load_user_config_from(&path).expect("sealed token should load with 0o644");
        let resolved = resolve_server_token(None, None, None, &cfg)
            .expect("unseal token")
            .expect("token present");
        assert_eq!(resolved.as_str(), "sealed-secret-token");
    }

    #[test]
    fn allow_dev_urls_precedence() {
        let cfg_false = UserConfig::default();
        let cfg_true = UserConfig {
            server: ServerUserConfig {
                allow_dev_urls: true,
                ..Default::default()
            },
        };

        assert!(!resolve_allow_dev_urls(None, &cfg_false));
        assert!(resolve_allow_dev_urls(None, &cfg_true));
        for truthy in ["1", "true", "TRUE", "yes", "YES", " true "] {
            assert!(resolve_allow_dev_urls(Some(truthy), &cfg_false));
        }
        for falsy in ["0", "false", "FALSE", "no", "NO", " false "] {
            assert!(!resolve_allow_dev_urls(Some(falsy), &cfg_true));
        }
        assert!(resolve_allow_dev_urls(Some("maybe"), &cfg_true));
        assert!(!resolve_allow_dev_urls(Some(""), &cfg_false));
    }

    #[test]
    fn server_url_precedence_and_no_server() {
        let cfg = UserConfig {
            server: ServerUserConfig {
                url: Some("https://cfg.example.com/".to_string()),
                ..Default::default()
            },
        };

        assert_eq!(
            resolve_server_url(
                Some("https://cli.example.com///"),
                false,
                Some("https://env.example.com"),
                &cfg,
                false
            )
            .unwrap()
            .as_deref(),
            Some("https://cli.example.com")
        );
        assert_eq!(
            resolve_server_url(None, false, Some("https://env.example.com/"), &cfg, false)
                .unwrap()
                .as_deref(),
            Some("https://env.example.com")
        );
        assert_eq!(
            resolve_server_url(None, false, None, &cfg, false)
                .unwrap()
                .as_deref(),
            Some("https://cfg.example.com")
        );
        assert_eq!(
            resolve_server_url(None, false, Some("   "), &UserConfig::default(), false).unwrap(),
            None
        );

        // --no-server suppresses env & config
        assert_eq!(
            resolve_server_url(None, true, Some("https://env.example.com"), &cfg, false).unwrap(),
            None
        );

        // --no-server + --server errors
        let err = resolve_server_url(Some("https://cli.example.com"), true, None, &cfg, false)
            .unwrap_err();
        assert!(err.contains("--no-server"), "unexpected error: {err}");
    }

    #[test]
    fn server_url_validation_fail_closed() {
        let cfg = UserConfig::default();

        // Plaintext non-loopback http:// rejected even with allow_dev=true
        let err = resolve_server_url(Some("http://example.com"), false, None, &cfg, false)
            .unwrap_err();
        assert!(err.contains("http://"), "unexpected error: {err}");
        let err = resolve_server_url(Some("http://example.com"), false, None, &cfg, true)
            .unwrap_err();
        assert!(err.contains("loopback"), "unexpected error: {err}");

        // Loopback http:// rejected when allow_dev=false, accepted when allow_dev=true
        assert!(resolve_server_url(Some("http://127.0.0.1:8080"), false, None, &cfg, false).is_err());
        assert_eq!(
            resolve_server_url(Some("http://127.0.0.1:8080/"), false, None, &cfg, true)
                .unwrap()
                .as_deref(),
            Some("http://127.0.0.1:8080")
        );

        // Link-local / metadata IP rejected when allow_dev=false
        assert!(resolve_server_url(Some("https://169.254.169.254"), false, None, &cfg, false).is_err());
    }

    #[test]
    fn server_token_precedence_and_sealed_unseal() {
        let _env = TestEnv::new("token-prec");
        let sealed = secrets::seal(b"cfg-secret").expect("seal config token");
        let cfg = UserConfig {
            server: ServerUserConfig {
                token: Some(sealed),
                ..Default::default()
            },
        };

        assert_eq!(
            resolve_server_token(Some("cli-tok"), Some("env-tok"), Some("leg-tok"), &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "cli-tok"
        );
        assert_eq!(
            resolve_server_token(None, Some("env-tok"), Some("leg-tok"), &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "env-tok"
        );
        assert_eq!(
            resolve_server_token(None, Some("  "), Some("leg-tok"), &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "leg-tok"
        );
        assert_eq!(
            resolve_server_token(None, None, None, &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "cfg-secret"
        );
        assert!(resolve_server_token(Some("  "), None, None, &UserConfig::default())
            .unwrap()
            .is_none());
    }

    #[test]
    fn from_env_wrappers_read_process_env() {
        let _env = TestEnv::new("from-env");
        let cfg = UserConfig::default();

        std::env::set_var(ENV_ALLOW_DEV_SERVER_URLS, "1");
        assert!(resolve_allow_dev_urls_from_env(&cfg));

        std::env::set_var(ENV_SERVER_URL, "http://127.0.0.1:9090/");
        assert_eq!(
            resolve_server_url_from_env(None, false, &cfg, true)
                .unwrap()
                .as_deref(),
            Some("http://127.0.0.1:9090")
        );

        std::env::set_var(ENV_LEGACY_ADMIN_TOKEN, "legacy-secret");
        assert_eq!(
            resolve_server_token_from_env(None, &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "legacy-secret"
        );

        std::env::set_var(ENV_SERVER_TOKEN, "primary-secret");
        assert_eq!(
            resolve_server_token_from_env(None, &cfg)
                .unwrap()
                .unwrap()
                .as_str(),
            "primary-secret"
        );
    }
}
