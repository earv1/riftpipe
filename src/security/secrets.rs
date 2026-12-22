//! Secrets at rest: a device master key in the OS key store, and secret files
//! sealed with it.
//!
//! The master key lives in the platform's key store — the macOS keychain
//! (`/usr/bin/security`), the freedesktop Secret Service (`secret-tool`, needs a
//! session bus), or, where there is neither (a container), an owner-only file
//! `<config>/keys/master`. The key never appears in a command line (it is handed
//! to the tool on stdin) nor in an error message.
//!
//! A sealed value is the text `rpsealed1:<hex(nonce ‖ ciphertext ‖ tag)>`
//! (XChaCha20-Poly1305 under `MeshCipher::from_local_key`). Readers accept a
//! sealed value and a plaintext (pre-upgrade) one; writers seal when the board
//! dir holds the [`MARKER_FILE`].

use riftpipe_core::security::crypto::{generate_secret, MeshCipher, SECRET_LEN};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use data_encoding::{HEXLOWER, HEXLOWER_PERMISSIVE};

pub const SEALED_PREFIX: &str = "rpsealed1:";
pub const MARKER_FILE: &str = ".riftpipe-sealed"; // in a board dir: write its secrets sealed

/// The key-store entry holding the master key.
const SERVICE: &str = "riftpipe";
const ACCOUNT: &str = "master";
const SECURITY_TOOL: &str = "/usr/bin/security";
/// `security find-generic-password`'s exit status for errSecItemNotFound.
const SECURITY_NOT_FOUND: i32 = 44;

/// A board dir's device signing seed (`sync::mesh::load_or_create_device`).
const DEVICE_FILE: &str = ".device";
pub(crate) const HOST_FILE: &str = ".riftpipe-host";
pub(crate) const HOST_FILE_V2: &str = ".riftpipe-host.v2";
pub(crate) const ENDPOINT_KEY_FILE: &str = ".riftpipe-endpoint";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    MacKeychain,
    SecretTool,
    File(PathBuf),
}

/// Default local config directory: `$RIFTPIPE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/riftpipe`,
/// else `$HOME/.config/riftpipe`.
pub(crate) fn default_config_dir() -> PathBuf {
    let env_non_empty = |k: &str| {
        std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
    };
    if let Some(dir) = env_non_empty("RIFTPIPE_CONFIG_DIR") {
        return dir;
    }
    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        return xdg.join("riftpipe");
    }
    let home = env_non_empty("HOME")
        .or_else(|| env_non_empty("USERPROFILE"))
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("riftpipe")
}

/// RIFTPIPE_KEYSTORE=file|keychain wins; else macOS with /usr/bin/security → MacKeychain; else
/// `secret-tool` on PATH and DBUS_SESSION_BUS_ADDRESS set → SecretTool; else File(config_dir()/keys).
/// `keychain` on a system other than macOS means SecretTool; any other value is ignored.
pub fn backend() -> Backend {
    let file = || Backend::File(default_config_dir().join("keys"));
    let mac = cfg!(target_os = "macos") && Path::new(SECURITY_TOOL).exists();
    match std::env::var("RIFTPIPE_KEYSTORE").as_deref() {
        Ok("file") => return file(),
        Ok("keychain") => return if mac { Backend::MacKeychain } else { Backend::SecretTool },
        _ => {}
    }
    if mac {
        Backend::MacKeychain
    } else if secret_tool_path().is_some()
        && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
    {
        Backend::SecretTool
    } else {
        file()
    }
}

/// `secret-tool` resolved on PATH (run by absolute path).
fn secret_tool_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("secret-tool"))
        .find(|p| p.is_file())
}

/// The cached master key. A Mutex rather than a OnceLock so a failed load isn't cached,
/// concurrent first calls mint only once in this process, and tests can clear it.
static MASTER_KEY: Mutex<Option<[u8; SECRET_LEN]>> = Mutex::new(None);

/// The device master key: read from the backend (service "riftpipe", account "master"), else
/// minted (`riftpipe_core::security::crypto::generate_secret()`), stored, read back and compared (Err if the read-back differs).
/// Cached process-wide.
pub fn master_key() -> io::Result<[u8; SECRET_LEN]> {
    let mut cached = MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(key) = *cached {
        return Ok(key);
    }
    let backend = backend();
    let key = match load_key(&backend)? {
        Some(key) => key,
        None => {
            let minted = generate_secret();
            let hex = HEXLOWER.encode(&minted);
            store_key(&backend, &hex)?;
            match load_key(&backend)? {
                Some(back) if back == minted => minted,
                Some(_) => {
                    return Err(io::Error::other(format!(
                        "{}: the stored device master key differs from the one just minted \
                         (another riftpipe minted one at the same time?) — run again",
                        backend_name(&backend)
                    )))
                }
                None => {
                    return Err(io::Error::other(format!(
                        "{}: the device master key just stored can't be read back",
                        backend_name(&backend)
                    )))
                }
            }
        }
    };
    *cached = Some(key);
    Ok(key)
}

#[cfg(test)]
pub(crate) fn reset_cache() {
    *MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn backend_name(backend: &Backend) -> String {
    match backend {
        Backend::MacKeychain => "security (macOS keychain)".to_string(),
        Backend::SecretTool => "secret-tool".to_string(),
        Backend::File(dir) => dir.join(ACCOUNT).display().to_string(),
    }
}

/// A stored key text → 32 bytes. A malformed entry is an error, never a reason to mint over it.
fn parse_key(backend: &Backend, text: &str) -> io::Result<[u8; SECRET_LEN]> {
    HEXLOWER_PERMISSIVE
        .decode(text.trim().as_bytes())
        .ok()
        .and_then(|bytes| <[u8; SECRET_LEN]>::try_from(bytes.as_slice()).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: the stored device master key is malformed", backend_name(backend)),
            )
        })
}

/// An `io::Error` naming the tool and its stderr, with the key (if it shows up there) cut out.
fn tool_error(tool: &str, what: &str, stderr: &[u8], key_hex: Option<&str>) -> io::Error {
    let mut text = String::from_utf8_lossy(stderr).trim().to_string();
    if let Some(hex) = key_hex {
        text = text.replace(hex, "<redacted>");
    }
    if text.is_empty() {
        io::Error::other(format!("{tool}: {what} failed"))
    } else {
        io::Error::other(format!("{tool}: {what} failed: {text}"))
    }
}

fn spawn_error(tool: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{tool}: couldn't run it: {e}"))
}

/// The stored master key, None when the backend has none.
fn load_key(backend: &Backend) -> io::Result<Option<[u8; SECRET_LEN]>> {
    match backend {
        Backend::MacKeychain => {
            let out = Command::new(SECURITY_TOOL)
                .args(["find-generic-password", "-s", SERVICE, "-a", ACCOUNT, "-w"])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| spawn_error("security", e))?;
            if out.status.success() {
                return parse_key(backend, &String::from_utf8_lossy(&out.stdout)).map(Some);
            }
            if out.status.code() == Some(SECURITY_NOT_FOUND) {
                return Ok(None);
            }
            Err(tool_error("security", "reading the device master key", &out.stderr, None))
        }
        Backend::SecretTool => {
            let tool = secret_tool_path()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "secret-tool: not on PATH"))?;
            let out = Command::new(tool)
                .args(["lookup", "service", SERVICE, "account", ACCOUNT])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| spawn_error("secret-tool", e))?;
            match classify_secret_tool_lookup(out.status.success(), out.status.code(), &out.stdout, &out.stderr) {
                LookupOutcome::Found => parse_key(backend, &String::from_utf8_lossy(&out.stdout)).map(Some),
                LookupOutcome::Missing => Ok(None),
                LookupOutcome::Failed => {
                    let what = match out.status.code() {
                        Some(c) => format!("reading the device master key (exit {c})"),
                        None => "reading the device master key (killed by a signal)".to_string(),
                    };
                    Err(tool_error("secret-tool", &what, &out.stderr, None))
                }
            }
        }
        Backend::File(dir) => {
            let path = dir.join(ACCOUNT);
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    tighten(&path, 0o600);
                    tighten(dir, 0o700);
                    parse_key(backend, &text).map(Some)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }
    }
}

/// What a `secret-tool lookup` run meant.
#[derive(Debug, PartialEq, Eq)]
enum LookupOutcome {
    Found,
    Missing,
    Failed,
}

/// Classify `secret-tool lookup`'s exit. "No key yet" is ONLY exit code 1 with empty stdout and
/// empty stderr; a signal, another code, or any D-Bus/keyring error text is a failure (never a
/// reason to mint a new key).
fn classify_secret_tool_lookup(success: bool, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> LookupOutcome {
    if success {
        return if stdout.is_empty() { LookupOutcome::Failed } else { LookupOutcome::Found };
    }
    if code == Some(1) && stdout.is_empty() && stderr.is_empty() {
        LookupOutcome::Missing
    } else {
        LookupOutcome::Failed
    }
}

/// Store a freshly minted key (hex). Never overwrites an existing entry: a concurrent
/// minter's key may already seal files, so a clash surfaces at the read-back instead.
fn store_key(backend: &Backend, hex: &str) -> io::Result<()> {
    match backend {
        Backend::MacKeychain => {
            // `security -i` reads its command from stdin, so the key stays out of argv.
            let line = format!("add-generic-password -s {SERVICE} -a {ACCOUNT} -w {hex}\n");
            run_with_stdin(Command::new(SECURITY_TOOL).arg("-i"), "security", &line, hex)
        }
        Backend::SecretTool => {
            let tool = secret_tool_path()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "secret-tool: not on PATH"))?;
            // libsecret's `store` REPLACES an item with the same attributes, so it can't be
            // trusted to refuse. The guard is this look-up right before storing: a key that
            // exists wins and is not touched. A small race remains between the look-up and the
            // store (two first-run minters): if both pass the look-up, the later store replaces
            // the earlier key. The read-back afterwards only detects a replacement that lands
            // before it. The race is narrowed, not closed.
            if load_key(backend)?.is_some() {
                return Ok(());
            }
            run_with_stdin(
                Command::new(tool).args([
                    "store",
                    "--label=riftpipe device key",
                    "service",
                    SERVICE,
                    "account",
                    ACCOUNT,
                ]),
                "secret-tool",
                hex,
                hex,
            )?;
            match load_key(backend)? {
                Some(back) if HEXLOWER.encode(&back) == hex => Ok(()),
                _ => Err(io::Error::other(
                    "secret-tool: the stored device master key differs from the one just stored \
                     (another riftpipe stored one at the same time?) — run again",
                )),
            }
        }
        Backend::File(dir) => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)?;
            tighten(dir, 0o700);
            let path = dir.join(ACCOUNT);
            let tmp = unique_tmp_path(&path);
            create_owner_only(&tmp, hex.as_bytes())?;
            // A hard link publishes the complete file atomically and fails if one exists.
            let linked = std::fs::hard_link(&tmp, &path);
            let _ = std::fs::remove_file(&tmp);
            match linked {
                Ok(()) => {
                    sync_dir(dir);
                    Ok(())
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
}

/// Run `cmd` with `input` on its stdin; Err naming `tool` and its stderr (with `key_hex` cut out).
fn run_with_stdin(cmd: &mut Command, tool: &str, input: &str, key_hex: &str) -> io::Result<()> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(tool, e))?;
    let written = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(input.as_bytes()))
        .unwrap_or(Ok(()));
    let out = child.wait_with_output().map_err(|e| spawn_error(tool, e))?;
    if !out.status.success() {
        return Err(tool_error(tool, "storing the device master key", &out.stderr, Some(key_hex)));
    }
    written.map_err(|e| io::Error::new(e.kind(), format!("{tool}: writing to its stdin: {e}")))
}

/// Loosened by hand (or umask) → back to `mode`. Best effort.
fn tighten(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o777 & !mode != 0) {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

/// A unique sibling temp path for `path`: `<path>.<pid>.<random>.tmp`, built from the OsStr.
pub(crate) fn unique_tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{}.{:016x}.tmp", std::process::id(), rand::random::<u64>()));
    PathBuf::from(name)
}

/// Create `path` (must not exist) with mode 0600, write `bytes`, fsync. Removes `path` on failure.
pub(crate) fn create_owner_only(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    let res = f.write_all(bytes).and_then(|()| f.sync_all());
    if res.is_err() {
        drop(f);
        let _ = std::fs::remove_file(path);
    }
    res
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    #[cfg(not(unix))]
    let _ = dir;
}

/// `rpsealed1:<hex(nonce ‖ ciphertext ‖ tag)>` under the device master key.
pub fn seal(plain: &[u8]) -> io::Result<String> {
    let key = master_key()?;
    let framed = MeshCipher::from_local_key(&key).seal(plain);
    Ok(format!("{SEALED_PREFIX}{}", HEXLOWER.encode(&framed)))
}

/// A sealed text → its plaintext; a text without the prefix → itself (legacy plaintext).
/// Err when sealed but it won't open (wrong/missing master key).
pub fn unseal(text: &str) -> io::Result<Vec<u8>> {
    let Some(body) = text.strip_prefix(SEALED_PREFIX) else {
        return Ok(text.as_bytes().to_vec());
    };
    let framed = HEXLOWER_PERMISSIVE
        .decode(body.trim().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a sealed secret is malformed"))?;
    let key = master_key()?;
    MeshCipher::from_local_key(&key).open(&framed).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a sealed secret won't open with this device's master key",
        )
    })
}

/// MARKER_FILE exists in `dir`.
pub fn is_sealed_dir(dir: &Path) -> bool {
    dir.join(MARKER_FILE).exists()
}

/// Write `contents` to `path` so it is NEVER readable by others, not even
/// briefly: a fresh tmp file created with mode 0600 (unix), then renamed over
/// `path` (which replaces any looser-permissioned file there). The parent dir is
/// fsynced after the rename (unix), so the new file survives a power loss.
pub(crate) fn write_owner_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    // Unique temp (never a shared name, never pre-unlinked); removed on any failure.
    let tmp = unique_tmp_path(path);
    create_owner_only(&tmp, contents)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// Write `bytes` to `path` owner-only (0600, via a .tmp + rename), sealed when `seal` is true.
pub fn write_secret_file(path: &Path, bytes: &[u8], seal: bool) -> io::Result<()> {
    if seal {
        write_owner_only(path, self::seal(bytes)?.as_bytes())
    } else {
        write_owner_only(path, bytes)
    }
}

/// `unseal` of the file's text; None when it's missing.
pub fn read_secret_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !bytes.starts_with(SEALED_PREFIX.as_bytes()) {
        return Ok(Some(bytes));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, format!("{}: a sealed secret is malformed", path.display()))
    })?;
    unseal(text)
        .map(Some)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// The `<dir>.ticket` sidecar next to `dir` (None for a dir without a name, like `/`).
fn ticket_sidecar(dir: &Path) -> Option<PathBuf> {
    let name = dir.file_name()?;
    let mut sidecar = name.to_os_string();
    sidecar.push(".ticket");
    Some(dir.with_file_name(sidecar))
}

/// Make `dir` sealed: for each of `.riftpipe-host`, `.device`, `.riftpipe-endpoint` in `dir` and the `<dir>.ticket`
/// sidecar that exists in plaintext, write the sealed copy to `<file>.sealed-tmp`, read it back,
/// unseal, compare, rename over the file; then create MARKER_FILE. Idempotent.
pub fn seal_dir(dir: &Path) -> io::Result<()> {
    let files = [
        Some(dir.join(HOST_FILE)),
        Some(dir.join(HOST_FILE_V2)),
        Some(dir.join(DEVICE_FILE)),
        Some(dir.join(ENDPOINT_KEY_FILE)),
        ticket_sidecar(dir),
    ];
    for path in files.into_iter().flatten() {
        seal_file_in_place(&path)?;
    }
    let marker = dir.join(MARKER_FILE);
    if !marker.exists() {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&marker)?.sync_all()?;
        sync_dir(dir);
    }
    Ok(())
}

/// A plaintext secret file → sealed, verified before the plaintext is replaced. Missing or
/// already sealed → untouched.
fn seal_file_in_place(path: &Path) -> io::Result<()> {
    let plain = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if plain.starts_with(SEALED_PREFIX.as_bytes()) {
        return Ok(());
    }
    write_secret_file_verified(path, &plain, true)
}

/// Write `bytes` to `path` owner-only, sealed when `seal` is true, verified before `path` is
/// replaced: a unique temp file is written, read back (unsealed) and compared with `bytes`, then
/// renamed over `path`. On any failure `path` is left as it was.
pub fn write_secret_file_verified(path: &Path, bytes: &[u8], seal: bool) -> io::Result<()> {
    let stored = if seal { self::seal(bytes)?.into_bytes() } else { bytes.to_vec() };
    let tmp = unique_tmp_path(path);
    create_owner_only(&tmp, &stored)?;
    let verified = read_secret_file(&tmp).and_then(|back| match back {
        Some(back) if back == bytes => Ok(()),
        _ => Err(io::Error::other(format!(
            "{}: the new copy didn't read back to what was written — left the file as it was",
            path.display()
        ))),
    });
    if let Err(e) = verified {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(parent);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env {
        _guard: std::sync::MutexGuard<'static, ()>,
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
        root: PathBuf,
    }

    impl Env {
        /// File backend under a fresh `<tmp>/cfg`, the cache cleared.
        fn new(label: &str) -> Env {
            let guard = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir().join(format!(
                "riftpipe-secrets-test-{label}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let prev = ["RIFTPIPE_KEYSTORE", "RIFTPIPE_CONFIG_DIR"]
                .into_iter()
                .map(|k| (k, std::env::var_os(k)))
                .collect();
            std::env::set_var("RIFTPIPE_KEYSTORE", "file");
            let env = Env { _guard: guard, prev, root };
            env.use_config("cfg");
            env
        }

        fn use_config(&self, name: &str) {
            std::env::set_var("RIFTPIPE_CONFIG_DIR", self.root.join(name));
            reset_cache();
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            for (k, v) in &self.prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            reset_cache();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn master_key_persists_across_a_cleared_cache() {
        let env = Env::new("persist");
        assert_eq!(backend(), Backend::File(env.root.join("cfg").join("keys")));
        let first = master_key().unwrap();
        reset_cache();
        assert_eq!(master_key().unwrap(), first);
        let stored = env.root.join("cfg/keys/master");
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), HEXLOWER.encode(&first));
        #[cfg(unix)]
        {
            assert_eq!(mode(&stored), 0o600);
            assert_eq!(mode(&env.root.join("cfg/keys")), 0o700);
        }
    }

    #[test]
    fn a_malformed_stored_key_is_an_error_not_a_new_key() {
        let env = Env::new("malformed");
        let keys = env.root.join("cfg/keys");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("master"), "not hex").unwrap();
        let err = master_key().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(keys.join("master")).unwrap(), "not hex", "never minted over");
    }

    #[test]
    fn seal_unseal_round_trip() {
        let _env = Env::new("roundtrip");
        for plain in [&b""[..], b"line one\nline two\n", &[0u8, 255, 7][..]] {
            let sealed = seal(plain).unwrap();
            assert!(sealed.starts_with(SEALED_PREFIX));
            assert_eq!(unseal(&sealed).unwrap(), plain);
        }
    }

    #[test]
    fn unseal_of_plaintext_returns_it() {
        let _env = Env::new("plaintext");
        assert_eq!(unseal("abc123\n").unwrap(), b"abc123\n");
    }

    #[test]
    fn unseal_with_another_master_key_fails() {
        let env = Env::new("otherkey");
        let sealed = seal(b"board secret").unwrap();
        env.use_config("other-cfg");
        let err = unseal(&sealed).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!err.to_string().contains("board secret"));
    }

    #[test]
    fn write_and_read_secret_file() {
        let env = Env::new("files");
        let sealed_path = env.root.join("sealed");
        write_secret_file(&sealed_path, b"s3cret", true).unwrap();
        assert!(std::fs::read_to_string(&sealed_path).unwrap().starts_with(SEALED_PREFIX));
        assert_eq!(read_secret_file(&sealed_path).unwrap().unwrap(), b"s3cret");
        let plain_path = env.root.join("plain");
        write_secret_file(&plain_path, b"s3cret", false).unwrap();
        assert_eq!(std::fs::read(&plain_path).unwrap(), b"s3cret");
        assert_eq!(read_secret_file(&plain_path).unwrap().unwrap(), b"s3cret");
        #[cfg(unix)]
        {
            assert_eq!(mode(&sealed_path), 0o600);
            assert_eq!(mode(&plain_path), 0o600);
        }
        assert_eq!(read_secret_file(&env.root.join("missing")).unwrap(), None);
    }

    #[test]
    fn seal_dir_seals_plaintext_files_once() {
        let env = Env::new("sealdir");
        let dir = env.root.join("alpha");
        std::fs::create_dir_all(&dir).unwrap();
        let host = dir.join(HOST_FILE);
        let host_text = format!("{}\n{}\n7\n", "ab".repeat(32), "cd".repeat(32));
        std::fs::write(&host, &host_text).unwrap();
        let ticket = env.root.join("alpha.ticket");
        std::fs::write(&ticket, "0123abcd").unwrap();
        let endpoint = dir.join(ENDPOINT_KEY_FILE);
        std::fs::write(&endpoint, "ef".repeat(32)).unwrap();
        assert!(!is_sealed_dir(&dir));

        seal_dir(&dir).unwrap();
        assert!(is_sealed_dir(&dir));
        assert!(std::fs::read_to_string(&host).unwrap().starts_with(SEALED_PREFIX));
        assert_eq!(read_secret_file(&host).unwrap().unwrap(), host_text.as_bytes());
        assert_eq!(read_secret_file(&ticket).unwrap().unwrap(), b"0123abcd");
        assert!(std::fs::read_to_string(&endpoint).unwrap().starts_with(SEALED_PREFIX));
        assert_eq!(read_secret_file(&endpoint).unwrap().unwrap(), "ef".repeat(32).as_bytes());
        assert!(!dir.join(DEVICE_FILE).exists(), "a missing file stays missing");
        assert!(!std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
        #[cfg(unix)]
        assert_eq!(mode(&host), 0o600);

        let before: Vec<_> = [&host, &ticket, &dir.join(MARKER_FILE)]
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        seal_dir(&dir).unwrap();
        let after: Vec<_> = [&host, &ticket, &dir.join(MARKER_FILE)]
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        assert_eq!(before, after, "a second seal_dir changes nothing");
    }

    #[test]
    fn seal_dir_seals_host_v2_in_place() {
        let env = Env::new("sealdirv2");
        let dir = env.root.join("beta");
        std::fs::create_dir_all(&dir).unwrap();
        let host_v2 = dir.join(HOST_FILE_V2);
        let raw = vec![1u8, 2, 3, 4, 5, 6];
        std::fs::write(&host_v2, &raw).unwrap();
        seal_dir(&dir).unwrap();
        assert!(is_sealed_dir(&dir));
        assert!(std::fs::read_to_string(&host_v2).unwrap().starts_with(SEALED_PREFIX));
        assert_eq!(read_secret_file(&host_v2).unwrap().unwrap(), raw);
    }

    #[test]
    fn secret_tool_lookup_classification() {
        use LookupOutcome::*;
        assert_eq!(classify_secret_tool_lookup(true, Some(0), b"ab", b""), Found);
        assert_eq!(classify_secret_tool_lookup(true, Some(0), b"", b""), Failed);
        assert_eq!(classify_secret_tool_lookup(false, Some(1), b"", b""), Missing);
        assert_eq!(classify_secret_tool_lookup(false, Some(1), b"", b"\n"), Failed);
        assert_eq!(classify_secret_tool_lookup(false, Some(1), b"x", b""), Failed);
        assert_eq!(classify_secret_tool_lookup(false, Some(2), b"", b""), Failed);
        assert_eq!(classify_secret_tool_lookup(false, None, b"", b""), Failed, "signal");
        assert_eq!(
            classify_secret_tool_lookup(false, Some(1), b"", b"Cannot autolaunch D-Bus"),
            Failed
        );
    }

    #[test]
    fn unique_tmp_paths_differ_and_keep_the_name() {
        let p = Path::new("/x/y/file");
        let (a, b) = (unique_tmp_path(p), unique_tmp_path(p));
        assert_ne!(a, b);
        assert!(a.to_string_lossy().starts_with("/x/y/file.") && a.to_string_lossy().ends_with(".tmp"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_rename_leaves_no_temp_file() {
        let env = Env::new("renamefail");
        let target = env.root.join("target");
        std::fs::create_dir_all(target.join("child")).unwrap(); // rename of a file onto a non-empty dir fails
        assert!(write_secret_file(&target, b"s3cret", false).is_err());
        assert!(write_secret_file(&target, b"s3cret", true).is_err());
        let strays: Vec<_> = std::fs::read_dir(&env.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(strays.is_empty(), "stray temp files: {strays:?}");
    }

    #[test]
    fn tool_errors_never_carry_the_key() {
        let hex = "ab".repeat(32);
        let err = tool_error("security", "storing", format!("bad line -w {hex}").as_bytes(), Some(&hex));
        assert!(!err.to_string().contains(&hex));
        assert!(err.to_string().starts_with("security: storing failed: "));
    }
}
