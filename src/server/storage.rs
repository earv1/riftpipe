//! Object storage abstraction for the on-demand board server.
//!
//! Provides one async [`Storage`] trait with two backends:
//! - [`LocalDirStorage`]: `DATA_DIR` filesystem backend using per-key advisory
//!   locks (`flock`), `sync_all`, and atomic rename, emulating ETag/`If-Match`
//!   and `If-None-Match: *`.
//! - [`S3Storage`]: pure-Rust AWS SigV4 HTTP client (`hmac` + `sha2` + `reqwest`)
//!   supporting S3, MinIO, R2, and GCS XML/HMAC, with optional `HEAD_S3_BUCKET`
//!   routing for public `heads/*` objects.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use data_encoding::HEXLOWER;
use futures_util::StreamExt;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

type HmacSha256 = Hmac<Sha256>;

const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_BODY_CAP: usize = 4096;

/// An object fetched from [`Storage`] along with its ETag for optimistic concurrency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredObject {
    pub bytes: Vec<u8>,
    pub etag: String,
}

/// Errors returned by [`Storage`] backends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    NotFound,
    PreconditionFailed,
    TooLarge,
    Http(u16, String),
    Io(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "object not found"),
            Self::PreconditionFailed => write!(f, "precondition failed"),
            Self::TooLarge => write!(f, "object exceeds max size"),
            Self::Http(code, msg) => write!(f, "storage HTTP {code}: {msg}"),
            Self::Io(msg) => write!(f, "storage I/O error: {msg}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Backend-agnostic object storage interface used by [`crate::server::bundle`].
#[async_trait]
pub trait Storage: Send + Sync {
    async fn get(&self, key: &str, max_bytes: usize) -> Result<StoredObject, StorageError>;
    async fn put_if_match(
        &self,
        key: &str,
        body: Vec<u8>,
        etag: &str,
    ) -> Result<String, StorageError>;
    async fn put_if_absent(&self, key: &str, body: Vec<u8>) -> Result<String, StorageError>;
    async fn put_public(
        &self,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
        cache_control: &str,
    ) -> Result<String, StorageError>;
    async fn delete(&self, key: &str) -> Result<(), StorageError>;
}

/// Validate a storage key, rejecting leading/trailing `/`, empty segments,
/// backslashes, NUL bytes, `.` / `..` traversal, and internal `.locks`.
pub fn validate_key(key: &str) -> Result<&str, StorageError> {
    if key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.contains('\\')
        || key.contains('\0')
    {
        return Err(StorageError::Io(format!("invalid storage key: {key:?}")));
    }
    let mut parts = key.split('/');
    let Some(first) = parts.next() else {
        return Err(StorageError::Io(format!("invalid storage key: {key:?}")));
    };
    if first == ".locks" {
        return Err(StorageError::Io(format!("reserved storage key prefix: {key:?}")));
    }
    for seg in std::iter::once(first).chain(parts) {
        if seg.is_empty() || seg == "." || seg == ".." || seg.chars().any(char::is_control) {
            return Err(StorageError::Io(format!("invalid storage key segment: {key:?}")));
        }
    }
    let mut comps = Path::new(key).components();
    if comps.clone().next().is_none() || !comps.all(|c| matches!(c, Component::Normal(_))) {
        return Err(StorageError::Io(format!("unsafe storage key path: {key:?}")));
    }
    Ok(key)
}

fn blake3_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(blake3::hash(bytes).as_bytes())
}

fn normalize_etag(etag: &str) -> &str {
    etag.trim().trim_matches('"')
}

/// Local filesystem backend rooted at `DATA_DIR`.
#[derive(Clone, Debug)]
pub struct LocalDirStorage {
    root: PathBuf,
}

impl LocalDirStorage {
    /// Create a local directory storage backend, creating `root` and `.locks/` if absent.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let root = root.into();
        std::fs::create_dir_all(root.join(".locks"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(
                root.join(".locks"),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        Ok(Self { root })
    }

    fn resolve_path(&self, key: &str) -> Result<PathBuf, StorageError> {
        let key = validate_key(key)?;
        let mut path = self.root.clone();
        for seg in key.split('/') {
            path.push(seg);
        }
        Ok(path)
    }

    async fn run_blocking<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(PathBuf) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || f(root))
            .await
            .map_err(|e| StorageError::Io(format!("blocking task failed: {e}")))?
    }
}

struct KeyLock {
    _file: File,
}

impl KeyLock {
    fn acquire(root: &Path, key: &str) -> Result<Self, StorageError> {
        let locks_dir = root.join(".locks");
        std::fs::create_dir_all(&locks_dir)?;
        let lock_path = locks_dir.join(format!("{}.lock", blake3_hex(key.as_bytes())));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(StorageError::Io(format!(
                            "timed out waiting for lock on key {key:?}"
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(StorageError::Io(e.to_string())),
            }
        }
    }
}

fn atomic_write(target: &Path, body: &[u8]) -> Result<(), StorageError> {
    let parent = target
        .parent()
        .ok_or_else(|| StorageError::Io("target path has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let mut tmp_name = target
        .file_name()
        .ok_or_else(|| StorageError::Io("target path has no file name".into()))?
        .to_os_string();
    tmp_name.push(format!(
        ".{}.{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(body)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, target)?;
        #[cfg(unix)]
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e.to_string()));
    }
    Ok(())
}

fn read_bounded(target: &Path, max_bytes: usize) -> Result<Vec<u8>, StorageError> {
    let file = match File::open(target) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StorageError::NotFound),
        Err(e) => return Err(StorageError::Io(e.to_string())),
    };
    if let Ok(meta) = file.metadata() {
        if meta.len() > max_bytes as u64 {
            return Err(StorageError::TooLarge);
        }
    }
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(StorageError::TooLarge);
    }
    Ok(buf)
}

#[async_trait]
impl Storage for LocalDirStorage {
    async fn get(&self, key: &str, max_bytes: usize) -> Result<StoredObject, StorageError> {
        let target = self.resolve_path(key)?;
        let key_owned = key.to_string();
        self.run_blocking(move |root| {
            let _lock = KeyLock::acquire(&root, &key_owned)?;
            let bytes = read_bounded(&target, max_bytes)?;
            let etag = blake3_hex(&bytes);
            Ok(StoredObject { bytes, etag })
        })
        .await
    }

    async fn put_if_match(
        &self,
        key: &str,
        body: Vec<u8>,
        etag: &str,
    ) -> Result<String, StorageError> {
        let target = self.resolve_path(key)?;
        let key_owned = key.to_string();
        let expected = etag.to_string();
        self.run_blocking(move |root| {
            let _lock = KeyLock::acquire(&root, &key_owned)?;
            let existing = match read_bounded(&target, usize::MAX - 1) {
                Ok(b) => b,
                Err(StorageError::NotFound) => return Err(StorageError::PreconditionFailed),
                Err(e) => return Err(e),
            };
            let current_etag = blake3_hex(&existing);
            if normalize_etag(&current_etag) != normalize_etag(&expected) {
                return Err(StorageError::PreconditionFailed);
            }
            atomic_write(&target, &body)?;
            Ok(blake3_hex(&body))
        })
        .await
    }

    async fn put_if_absent(&self, key: &str, body: Vec<u8>) -> Result<String, StorageError> {
        let target = self.resolve_path(key)?;
        let key_owned = key.to_string();
        self.run_blocking(move |root| {
            let _lock = KeyLock::acquire(&root, &key_owned)?;
            if target.symlink_metadata().is_ok() {
                return Err(StorageError::PreconditionFailed);
            }
            atomic_write(&target, &body)?;
            Ok(blake3_hex(&body))
        })
        .await
    }

    async fn put_public(
        &self,
        key: &str,
        body: Vec<u8>,
        _content_type: &str,
        _cache_control: &str,
    ) -> Result<String, StorageError> {
        let target = self.resolve_path(key)?;
        let key_owned = key.to_string();
        self.run_blocking(move |root| {
            let _lock = KeyLock::acquire(&root, &key_owned)?;
            atomic_write(&target, &body)?;
            Ok(blake3_hex(&body))
        })
        .await
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let target = self.resolve_path(key)?;
        let key_owned = key.to_string();
        self.run_blocking(move |root| {
            let _lock = KeyLock::acquire(&root, &key_owned)?;
            match std::fs::remove_file(&target) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(StorageError::Io(e.to_string())),
            }
        })
        .await
    }
}

/// Configuration for [`S3Storage`].
#[derive(Clone, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
    pub head_bucket: Option<String>,
    pub prefix: Option<String>,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[REDACTED]")
            .field("path_style", &self.path_style)
            .field("head_bucket", &self.head_bucket)
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl Zeroize for S3Config {
    fn zeroize(&mut self) {
        self.secret_access_key.zeroize();
    }
}

impl Drop for S3Config {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for S3Config {}

impl S3Config {
    /// Load S3 configuration from environment variables.
    pub fn from_env() -> Result<Self, String> {
        let bucket = non_empty_env("S3_BUCKET")
            .ok_or_else(|| "S3_BUCKET must be set and non-empty".to_string())?;
        let region = non_empty_env("S3_REGION").unwrap_or_else(|| "us-east-1".to_string());
        let endpoint = non_empty_env("S3_ENDPOINT")
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let access_key_id = non_empty_env("S3_ACCESS_KEY_ID")
            .ok_or_else(|| "S3_ACCESS_KEY_ID must be set when S3_BUCKET is configured".to_string())?;
        let secret_access_key = non_empty_env("S3_SECRET_ACCESS_KEY").ok_or_else(|| {
            "S3_SECRET_ACCESS_KEY must be set when S3_BUCKET is configured".to_string()
        })?;
        let path_style = non_empty_env("S3_PATH_STYLE")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        let head_bucket = non_empty_env("HEAD_S3_BUCKET");
        let prefix = non_empty_env("S3_PREFIX")
            .map(|p| p.trim_matches('/').to_string())
            .filter(|p| !p.is_empty());

        Ok(Self {
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            path_style,
            head_bucket,
            prefix,
        })
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn validate_bucket(name: &str, label: &str) -> Result<(), StorageError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains('?')
        || name.contains('#')
        || name.contains('@')
        || name.contains(':')
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(StorageError::Io(format!("invalid {label}: {name:?}")));
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<(), StorageError> {
    if prefix.is_empty()
        || prefix.starts_with('/')
        || prefix.ends_with('/')
        || prefix.contains('\\')
        || prefix.contains('\0')
    {
        return Err(StorageError::Io(format!("invalid S3_PREFIX: {prefix:?}")));
    }
    for seg in prefix.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.chars().any(char::is_control)
        {
            return Err(StorageError::Io(format!(
                "invalid S3_PREFIX segment: {prefix:?}"
            )));
        }
    }
    Ok(())
}

/// S3-compatible object storage backend signed with pure-Rust AWS SigV4.
#[derive(Clone)]
pub struct S3Storage {
    client: reqwest::Client,
    config: S3Config,
    endpoint_url: Url,
}

impl fmt::Debug for S3Storage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Storage")
            .field("config", &self.config)
            .field("endpoint_url", &self.endpoint_url.as_str())
            .finish()
    }
}

impl S3Storage {
    /// Construct an [`S3Storage`] client from [`S3Config`].
    pub fn new(config: S3Config) -> Result<Self, StorageError> {
        validate_bucket(&config.bucket, "S3_BUCKET")?;
        if let Some(ref head_bucket) = config.head_bucket {
            validate_bucket(head_bucket, "HEAD_S3_BUCKET")?;
        }
        if let Some(ref prefix) = config.prefix {
            validate_prefix(prefix)?;
        }
        let endpoint_url = Url::parse(&config.endpoint)
            .map_err(|e| StorageError::Io(format!("invalid S3_ENDPOINT: {e}")))?;
        if !matches!(endpoint_url.scheme(), "http" | "https") {
            return Err(StorageError::Io(format!(
                "S3_ENDPOINT scheme must be http or https, got {}",
                endpoint_url.scheme()
            )));
        }
        if endpoint_url.host_str().is_none() {
            return Err(StorageError::Io("S3_ENDPOINT missing host".into()));
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(S3_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| StorageError::Io(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            config,
            endpoint_url,
        })
    }

    /// Construct [`S3Storage`] from environment variables (`S3_*` and optional `HEAD_S3_BUCKET`).
    pub fn from_env() -> Result<Self, String> {
        let cfg = S3Config::from_env()?;
        Self::new(cfg).map_err(|e| e.to_string())
    }

    fn resolve_target(&self, key: &str) -> Result<(&str, String), StorageError> {
        let key = validate_key(key)?;
        let bucket = if key.starts_with("heads/") {
            self.config
                .head_bucket
                .as_deref()
                .unwrap_or(&self.config.bucket)
        } else {
            &self.config.bucket
        };
        let full_key = match self.config.prefix.as_deref() {
            Some(prefix) if !prefix.is_empty() => format!("{prefix}/{key}"),
            _ => key.to_string(),
        };
        Ok((bucket, full_key))
    }

    fn build_request_parts(&self, bucket: &str, object_key: &str) -> (String, String, String) {
        let base_host = self.endpoint_url.host_str().expect("validated host");
        let host_header = if self.config.path_style {
            match self.endpoint_url.port() {
                Some(p) => format!("{base_host}:{p}"),
                None => base_host.to_string(),
            }
        } else {
            match self.endpoint_url.port() {
                Some(p) => format!("{bucket}.{base_host}:{p}"),
                None => format!("{bucket}.{base_host}"),
            }
        };

        let base_path = self.endpoint_url.path().trim_end_matches('/');
        let encoded_key = aws_uri_encode(object_key, false);
        let canonical_uri = if self.config.path_style {
            let encoded_bucket = aws_uri_encode(bucket, true);
            format!("{base_path}/{encoded_bucket}/{encoded_key}")
        } else {
            format!("{base_path}/{encoded_key}")
        };
        let url = format!(
            "{}://{}{}",
            self.endpoint_url.scheme(),
            host_header,
            canonical_uri
        );
        (url, host_header, canonical_uri)
    }

    async fn send_signed(
        &self,
        method: reqwest::Method,
        key: &str,
        extra_headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<reqwest::Response, StorageError> {
        let (bucket, object_key) = self.resolve_target(key)?;
        let (url, host_header, canonical_uri) = self.build_request_parts(bucket, &object_key);
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| StorageError::Io(format!("system clock before UNIX_EPOCH: {e}")))?
            .as_secs();

        let signed = sign_sigv4(
            method.as_str(),
            &canonical_uri,
            "",
            &host_header,
            extra_headers,
            &body,
            &self.config.region,
            "s3",
            &self.config.access_key_id,
            &self.config.secret_access_key,
            unix_secs,
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("host"),
            HeaderValue::from_str(&host_header)
                .map_err(|e| StorageError::Io(format!("invalid host header: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static("x-amz-date"),
            HeaderValue::from_str(&signed.amz_date)
                .map_err(|e| StorageError::Io(format!("invalid x-amz-date: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderValue::from_str(&signed.payload_hash)
                .map_err(|e| StorageError::Io(format!("invalid x-amz-content-sha256: {e}")))?,
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            HeaderValue::from_str(&signed.authorization)
                .map_err(|e| StorageError::Io(format!("invalid authorization header: {e}")))?,
        );
        for &(k, v) in extra_headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| StorageError::Io(format!("invalid header name {k}: {e}")))?;
            let val = HeaderValue::from_str(v)
                .map_err(|e| StorageError::Io(format!("invalid header value for {k}: {e}")))?;
            headers.insert(name, val);
        }

        let attach_body = method == reqwest::Method::PUT || !body.is_empty();
        if method == reqwest::Method::PUT {
            headers.insert(
                reqwest::header::CONTENT_LENGTH,
                HeaderValue::from(body.len()),
            );
        }
        let mut req = self.client.request(method, &url).headers(headers);
        if attach_body {
            req = req.body(body);
        }
        req.send()
            .await
            .map_err(|e| StorageError::Io(format!("S3 request failed: {e}")))
    }

    async fn read_error_snippet(resp: reqwest::Response) -> String {
        let mut snippet = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { break };
            let remaining = ERROR_BODY_CAP.saturating_sub(snippet.len());
            if remaining == 0 {
                break;
            }
            let take = chunk.len().min(remaining);
            snippet.extend_from_slice(&chunk[..take]);
        }
        String::from_utf8_lossy(&snippet).into_owned()
    }

    fn extract_etag(resp: &reqwest::Response) -> Result<String, StorageError> {
        resp.headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StorageError::Io("S3 response missing ETag header".into()))
    }
}

#[async_trait]
impl Storage for S3Storage {
    async fn get(&self, key: &str, max_bytes: usize) -> Result<StoredObject, StorageError> {
        let resp = self
            .send_signed(reqwest::Method::GET, key, &[], Vec::new())
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StorageError::NotFound);
        }
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Err(StorageError::PreconditionFailed);
        }
        if !status.is_success() {
            let msg = Self::read_error_snippet(resp).await;
            return Err(StorageError::Http(status.as_u16(), msg));
        }
        if resp
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(StorageError::TooLarge);
        }
        let etag = Self::extract_etag(&resp)?;
        let mut bytes = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| StorageError::Io(format!("S3 response stream error: {e}")))?;
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(StorageError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(StoredObject { bytes, etag })
    }

    async fn put_if_match(
        &self,
        key: &str,
        body: Vec<u8>,
        etag: &str,
    ) -> Result<String, StorageError> {
        let resp = self
            .send_signed(reqwest::Method::PUT, key, &[("if-match", etag)], body)
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StorageError::NotFound);
        }
        if matches!(
            status,
            reqwest::StatusCode::PRECONDITION_FAILED | reqwest::StatusCode::CONFLICT
        ) {
            return Err(StorageError::PreconditionFailed);
        }
        if !status.is_success() {
            let msg = Self::read_error_snippet(resp).await;
            return Err(StorageError::Http(status.as_u16(), msg));
        }
        Self::extract_etag(&resp)
    }

    async fn put_if_absent(&self, key: &str, body: Vec<u8>) -> Result<String, StorageError> {
        let resp = self
            .send_signed(reqwest::Method::PUT, key, &[("if-none-match", "*")], body)
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StorageError::NotFound);
        }
        if matches!(
            status,
            reqwest::StatusCode::PRECONDITION_FAILED | reqwest::StatusCode::CONFLICT
        ) {
            return Err(StorageError::PreconditionFailed);
        }
        if !status.is_success() {
            let msg = Self::read_error_snippet(resp).await;
            return Err(StorageError::Http(status.as_u16(), msg));
        }
        Self::extract_etag(&resp)
    }

    async fn put_public(
        &self,
        key: &str,
        body: Vec<u8>,
        content_type: &str,
        cache_control: &str,
    ) -> Result<String, StorageError> {
        let resp = self
            .send_signed(
                reqwest::Method::PUT,
                key,
                &[
                    ("cache-control", cache_control),
                    ("content-type", content_type),
                ],
                body,
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let msg = Self::read_error_snippet(resp).await;
            return Err(StorageError::Http(status.as_u16(), msg));
        }
        Self::extract_etag(&resp)
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let resp = self
            .send_signed(reqwest::Method::DELETE, key, &[], Vec::new())
            .await?;
        let status = resp.status();
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let msg = Self::read_error_snippet(resp).await;
        Err(StorageError::Http(status.as_u16(), msg))
    }
}

/// Select [`S3Storage`] when `S3_BUCKET` is set, otherwise [`LocalDirStorage`] from `DATA_DIR`.
pub fn storage_from_env() -> Result<Arc<dyn Storage>, String> {
    if non_empty_env("S3_BUCKET").is_some() {
        let s3 = S3Storage::from_env()?;
        return Ok(Arc::new(s3));
    }
    let dir = non_empty_env("DATA_DIR")
        .ok_or_else(|| "either S3_BUCKET or DATA_DIR must be set".to_string())?;
    let local = LocalDirStorage::new(dir).map_err(|e| e.to_string())?;
    Ok(Arc::new(local))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SigV4Signed {
    amz_date: String,
    payload_hash: String,
    canonical_request: String,
    string_to_sign: String,
    authorization: String,
}

fn sha256_hex(data: &[u8]) -> String {
    if data.is_empty() {
        return EMPTY_SHA256_HEX.to_string();
    }
    HEXLOWER.encode(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(msg);
    mac.finalize().into_bytes().into()
}

fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unreserved = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        );
        if unreserved || (!encode_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Convert UNIX epoch seconds into `(amz_date, date_stamp)` in UTC using
/// Howard Hinnant's civil-from-days algorithm.
fn format_amz_date(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{min:02}{sec:02}Z");
    (amz_date, date_stamp)
}

#[allow(clippy::too_many_arguments)]
fn sign_sigv4(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    host: &str,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
    unix_secs: u64,
) -> SigV4Signed {
    let (amz_date, date_stamp) = format_amz_date(unix_secs);
    let payload_hash = sha256_hex(payload);

    let mut headers: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    headers
        .entry("host".to_string())
        .or_default()
        .push(host.trim().to_string());
    headers
        .entry("x-amz-content-sha256".to_string())
        .or_default()
        .push(payload_hash.clone());
    headers
        .entry("x-amz-date".to_string())
        .or_default()
        .push(amz_date.clone());
    for &(k, v) in extra_headers {
        let val = v.split_whitespace().collect::<Vec<_>>().join(" ");
        headers
            .entry(k.to_ascii_lowercase())
            .or_default()
            .push(val);
    }

    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(headers.len());
    for (k, vals) in &headers {
        signed_names.push(k.as_str());
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(&vals.join(","));
        canonical_headers.push('\n');
    }
    let signed_headers = signed_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let hashed_request = sha256_hex(canonical_request.as_bytes());
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{hashed_request}");

    let k_secret = Zeroizing::new(format!("AWS4{secret_key}"));
    let k_date = Zeroizing::new(hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes()));
    let k_region = Zeroizing::new(hmac_sha256(k_date.as_ref(), region.as_bytes()));
    let k_service = Zeroizing::new(hmac_sha256(k_region.as_ref(), service.as_bytes()));
    let k_signing = Zeroizing::new(hmac_sha256(k_service.as_ref(), b"aws4_request"));
    let signature = HEXLOWER.encode(&hmac_sha256(k_signing.as_ref(), string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    SigV4Signed {
        amz_date,
        payload_hash,
        canonical_request,
        string_to_sign,
        authorization,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-storage-test-{}-{}-{tag}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn local_dir_rejects_path_traversal_and_invalid_keys() {
        let dir = temp_dir("traversal");
        let store = LocalDirStorage::new(&dir).unwrap();
        for bad in [
            "",
            "/leading",
            "trailing/",
            "../escape",
            "a/../b",
            "./dot",
            "a/./b",
            "a//b",
            "a\\b",
            "a\0b",
            ".locks/x",
        ] {
            assert!(
                matches!(store.get(bad, 1024).await, Err(StorageError::Io(_))),
                "expected invalid key rejection for {bad:?}"
            );
            assert!(
                matches!(
                    store.put_if_absent(bad, b"x".to_vec()).await,
                    Err(StorageError::Io(_))
                ),
                "expected invalid key rejection for put on {bad:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_dir_put_if_absent_race_and_put_if_match_mismatch() {
        let dir = temp_dir("race");
        let store = Arc::new(LocalDirStorage::new(&dir).unwrap());

        let mut tasks = Vec::new();
        for i in 0..8u8 {
            let s = Arc::clone(&store);
            tasks.push(tokio::spawn(async move {
                s.put_if_absent("server/identity.enc", vec![i]).await
            }));
        }
        let mut successes = 0usize;
        let mut conflicts = 0usize;
        let mut winner_etag = None;
        for t in tasks {
            match t.await.unwrap() {
                Ok(etag) => {
                    successes += 1;
                    winner_etag = Some(etag);
                }
                Err(StorageError::PreconditionFailed) => conflicts += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(successes, 1, "exactly one put_if_absent wins");
        assert_eq!(conflicts, 7, "all losing racers get PreconditionFailed");

        let etag = winner_etag.unwrap();
        assert_eq!(
            store
                .put_if_match("server/identity.enc", b"v2".to_vec(), "wrong-etag")
                .await,
            Err(StorageError::PreconditionFailed)
        );
        assert_eq!(
            store
                .put_if_match("meta/missing.rpm", b"v1".to_vec(), &etag)
                .await,
            Err(StorageError::PreconditionFailed)
        );

        let etag2 = store
            .put_if_match("server/identity.enc", b"v2".to_vec(), &etag)
            .await
            .unwrap();
        assert_ne!(etag2, etag);
        let loaded = store.get("server/identity.enc", 64).await.unwrap();
        assert_eq!(loaded.bytes, b"v2");
        assert_eq!(loaded.etag, etag2);

        store.delete("server/identity.enc").await.unwrap();
        assert_eq!(
            store.get("server/identity.enc", 64).await,
            Err(StorageError::NotFound)
        );
        store.delete("server/identity.enc").await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_dir_enforces_max_bytes_bomb_cap() {
        let dir = temp_dir("maxbytes");
        let store = LocalDirStorage::new(&dir).unwrap();
        store
            .put_public(
                "heads/abc",
                vec![0x55; 200],
                "application/octet-stream",
                "no-store",
            )
            .await
            .unwrap();

        assert_eq!(
            store.get("heads/abc", 199).await,
            Err(StorageError::TooLarge)
        );
        assert_eq!(store.get("heads/abc", 200).await.unwrap().bytes.len(), 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sigv4_canonical_signature_vector() {
        // Official AWS S3 SigV4 GET Object test vector:
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        // 2013-05-24T00:00:00Z = 1369353600
        let signed = sign_sigv4(
            "GET",
            "/test.txt",
            "",
            "examplebucket.s3.amazonaws.com",
            &[("Range", "bytes=0-9")],
            b"",
            "us-east-1",
            "s3",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            1_369_353_600,
        );

        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(
            signed.canonical_request,
            concat!(
                "GET\n",
                "/test.txt\n",
                "\n",
                "host:examplebucket.s3.amazonaws.com\n",
                "range:bytes=0-9\n",
                "x-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
                "x-amz-date:20130524T000000Z\n",
                "\n",
                "host;range;x-amz-content-sha256;x-amz-date\n",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            )
        );
        assert_eq!(
            signed.string_to_sign,
            concat!(
                "AWS4-HMAC-SHA256\n",
                "20130524T000000Z\n",
                "20130524/us-east-1/s3/aws4_request\n",
                "7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972"
            )
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn s3_storage_routes_heads_to_head_bucket_and_supports_path_or_vhost() {
        let cfg = S3Config {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "riftpipe-private".into(),
            region: "us-east-1".into(),
            access_key_id: "minioadmin".into(),
            secret_access_key: "minioadmin".into(),
            path_style: true,
            head_bucket: Some("riftpipe-heads".into()),
            prefix: Some("env1".into()),
        };
        let s3 = S3Storage::new(cfg).unwrap();

        let (b1, k1) = s3.resolve_target("bundles/abcd.rpb").unwrap();
        assert_eq!(b1, "riftpipe-private");
        assert_eq!(k1, "env1/bundles/abcd.rpb");
        let (u1, h1, uri1) = s3.build_request_parts(b1, &k1);
        assert_eq!(h1, "127.0.0.1:9000");
        assert_eq!(uri1, "/riftpipe-private/env1/bundles/abcd.rpb");
        assert_eq!(u1, "http://127.0.0.1:9000/riftpipe-private/env1/bundles/abcd.rpb");

        let (b2, k2) = s3.resolve_target("heads/0123").unwrap();
        assert_eq!(b2, "riftpipe-heads");
        assert_eq!(k2, "env1/heads/0123");
        let (u2, _, _) = s3.build_request_parts(b2, &k2);
        assert_eq!(u2, "http://127.0.0.1:9000/riftpipe-heads/env1/heads/0123");
    }
    #[test]
    fn s3_config_and_storage_debug_redacts_secret_and_zeroizes_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<S3Config>();

        let secret = "super-secret-s3-key-do-not-log";
        let mut cfg = S3Config {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "riftpipe-private".into(),
            region: "us-east-1".into(),
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: secret.into(),
            path_style: true,
            head_bucket: None,
            prefix: None,
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(cfg_dbg.contains("[REDACTED]"), "S3Config Debug must redact secret");
        assert!(
            !cfg_dbg.contains(secret),
            "S3Config Debug must not leak secret_access_key"
        );

        let s3 = S3Storage::new(cfg.clone()).unwrap();
        let s3_dbg = format!("{s3:?}");
        assert!(s3_dbg.contains("[REDACTED]"), "S3Storage Debug must redact secret");
        assert!(
            !s3_dbg.contains(secret),
            "S3Storage Debug must not leak secret_access_key"
        );

        cfg.zeroize();
        assert!(cfg.secret_access_key.is_empty());
    }

    #[test]
    fn s3_storage_validates_bucket_and_prefix_and_preserves_encoded_base_path() {
        let base_cfg = || S3Config {
            endpoint: "http://127.0.0.1:9000/s3%20proxy/".into(),
            bucket: "riftpipe-private".into(),
            region: "us-east-1".into(),
            access_key_id: "minioadmin".into(),
            secret_access_key: "minioadmin".into(),
            path_style: true,
            head_bucket: Some("riftpipe-heads".into()),
            prefix: Some("env1/prod".into()),
        };

        for bad_bucket in ["", "a/b", "..", "../evil", "a..b", ".hidden", "bkt.", "a?b", "a@b", "a:80"] {
            let mut cfg = base_cfg();
            cfg.bucket = bad_bucket.into();
            assert!(
                matches!(S3Storage::new(cfg), Err(StorageError::Io(_))),
                "expected invalid bucket rejection for {bad_bucket:?}"
            );

            let mut cfg = base_cfg();
            cfg.head_bucket = Some(bad_bucket.into());
            assert!(
                matches!(S3Storage::new(cfg), Err(StorageError::Io(_))),
                "expected invalid head_bucket rejection for {bad_bucket:?}"
            );
        }

        for bad_prefix in ["", "/leading", "trailing/", "a//b", ".", "..", "a/../b", "a/./b", "a\\b", "a\0b"] {
            let mut cfg = base_cfg();
            cfg.prefix = Some(bad_prefix.into());
            assert!(
                matches!(S3Storage::new(cfg), Err(StorageError::Io(_))),
                "expected invalid prefix rejection for {bad_prefix:?}"
            );
        }

        let s3 = S3Storage::new(base_cfg()).unwrap();
        let (url, host, uri) = s3.build_request_parts("riftpipe-private", "env1/prod/my file.rpb");
        assert_eq!(host, "127.0.0.1:9000");
        assert_eq!(
            uri,
            "/s3%20proxy/riftpipe-private/env1/prod/my%20file.rpb",
            "endpoint base_path must not be double-encoded"
        );
        assert_eq!(
            url,
            "http://127.0.0.1:9000/s3%20proxy/riftpipe-private/env1/prod/my%20file.rpb"
        );
    }

    #[tokio::test]
    async fn s3_storage_maps_409_conflict_and_attaches_empty_put_body() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().unwrap().port();
        let seen_empty_put_headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_bg = Arc::clone(&seen_empty_put_headers);

        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept connection");
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut header_lines = Vec::new();
                let mut content_len: usize = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    header_lines.push(trimmed.to_string());
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                }

                let has_cond = header_lines.iter().any(|h| {
                    let lower = h.to_ascii_lowercase();
                    lower.starts_with("if-match:") || lower.starts_with("if-none-match:")
                });
                if has_cond {
                    let resp = concat!(
                        "HTTP/1.1 409 Conflict\r\n",
                        "Content-Length: 26\r\n",
                        "Connection: close\r\n",
                        "\r\n",
                        "ConditionalRequestConflict"
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    *seen_bg.lock().unwrap() = header_lines;
                    let resp = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "ETag: \"empty-etag\"\r\n",
                        "Content-Length: 0\r\n",
                        "Connection: close\r\n",
                        "\r\n"
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let cfg = S3Config {
            endpoint: format!("http://127.0.0.1:{port}"),
            bucket: "test-bucket".into(),
            region: "us-east-1".into(),
            access_key_id: "testkey".into(),
            secret_access_key: "testsecret".into(),
            path_style: true,
            head_bucket: None,
            prefix: None,
        };
        let s3 = S3Storage::new(cfg).unwrap();

        assert_eq!(
            s3.put_if_match("meta/abc.rpm", b"v1".to_vec(), "\"etag0\"").await,
            Err(StorageError::PreconditionFailed)
        );
        assert_eq!(
            s3.put_if_absent("server/identity.enc", b"v1".to_vec()).await,
            Err(StorageError::PreconditionFailed)
        );
        let etag = s3
            .put_public(
                "heads/empty",
                Vec::new(),
                "application/octet-stream",
                "no-store",
            )
            .await
            .expect("empty PUT succeeds");
        assert_eq!(etag, "\"empty-etag\"");

        handle.join().unwrap();
        let headers = seen_empty_put_headers.lock().unwrap();
        assert!(
            headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("content-length: 0")),
            "empty PUT must send Content-Length: 0 on the wire, got headers: {headers:?}"
        );
    }
}
