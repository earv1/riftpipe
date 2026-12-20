//! Generic TimescaleDB / PostgreSQL [`TelemetrySink`] implementation
//! (`docs/telemetry.md` §5, gated behind the optional `telemetry-postgres` feature).
//!
//! Security & durability invariants:
//! - Strict SQL identifier validation (`validate_pg_ident`) prevents injection in schema/table DDL.
//! - Uses `postgres::Config` struct setters for `PG*` environment variables so passwords with
//!   special characters never break URL parsing; passwords are never logged in `Debug` or errors.
//! - `ingest()` executes the entire batch inside one Postgres transaction with
//!   `ON CONFLICT (ts, board_fp, device_id, wal_path, writer, seq) DO NOTHING` and drops the cached
//!   client on any DB error so the next poll reconnects cleanly without advancing
//!   `checkpoints/aggregator.json`.

use std::fmt;
use std::time::Duration;

use postgres::config::SslMode;
use postgres::types::ToSql;
use postgres::{Client, Config, NoTls};
use riftpipe_core::sync::status::SyncHealthState;
use riftpipe_core::sync::telemetry::{ConnKind, TelemetryClient, TelemetryKind};
use riftpipe_core::sync::telemetry_manifest::TelemetryRecord;

use crate::sync::telemetry_collector::TelemetrySink;

/// Default PostgreSQL schema for telemetry snapshots.
pub const DEFAULT_PG_SCHEMA: &str = "riftpipe";

/// Default PostgreSQL / TimescaleDB hypertable name for telemetry snapshots.
pub const DEFAULT_PG_TABLE: &str = "telemetry_snapshots";

/// Default TCP/connection timeout for PostgreSQL connections.
pub const DEFAULT_PG_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default TimescaleDB compression policy interval (in days).
pub const DEFAULT_PG_COMPRESSION_AFTER_DAYS: u32 = 7;

/// Default TimescaleDB retention policy interval (in days).
pub const DEFAULT_PG_RETENTION_DAYS: u32 = 90;

/// Validate a PostgreSQL unquoted lowercase identifier (schema or table name).
///
/// Must be non-empty, `<= 63` bytes (Postgres `NAMEDATALEN - 1`), start with ASCII lowercase
/// `a-z` or `_`, and contain only `a-z`, `0-9`, or `_`.
pub fn validate_pg_ident(s: &str) -> Result<&str, String> {
    if s.is_empty() {
        return Err("postgres identifier must not be empty".into());
    }
    if s.len() > 63 {
        return Err(format!(
            "postgres identifier {s:?} exceeds maximum length of 63 bytes"
        ));
    }
    let bytes = s.as_bytes();
    if !matches!(bytes[0], b'a'..=b'z' | b'_') {
        return Err(format!(
            "postgres identifier {s:?} must start with lowercase ASCII letter or '_'"
        ));
    }
    if !bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(format!(
            "postgres identifier {s:?} may only contain lowercase ASCII letters, digits, or '_'"
        ));
    }
    Ok(s)
}

/// Configuration for [`PostgresTelemetrySink`].
#[derive(Clone)]
pub struct PostgresTelemetryConfig {
    pg_config: Config,
    pub schema: String,
    pub table: String,
    pub connect_timeout: Duration,
    pub compression_after_days: Option<u32>,
    pub retention_days: Option<u32>,
}

impl fmt::Debug for PostgresTelemetryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresTelemetryConfig")
            .field("hosts", &self.pg_config.get_hosts())
            .field("ports", &self.pg_config.get_ports())
            .field("user", &self.pg_config.get_user())
            .field("dbname", &self.pg_config.get_dbname())
            .field("ssl_mode", &self.pg_config.get_ssl_mode())
            .field("schema", &self.schema)
            .field("table", &self.table)
            .field("connect_timeout", &self.connect_timeout)
            .field("compression_after_days", &self.compression_after_days)
            .field("retention_days", &self.retention_days)
            .finish()
    }
}

fn check_sslmode_str(mode: &str) -> Result<SslMode, String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "disable" => Ok(SslMode::Disable),
        "prefer" | "allow" => Ok(SslMode::Prefer),
        "require" | "verify-ca" | "verify-full" => Err(format!(
            "unsupported sslmode={mode:?}: telemetry-postgres uses NoTls; use sslmode=disable, prefer, or allow"
        )),
        other => Err(format!(
            "invalid PGSSLMODE/sslmode {other:?}: expected disable, prefer, or allow"
        )),
    }
}

fn check_url_sslmode(raw: &str) -> Result<(), String> {
    if let Ok(parsed) = url::Url::parse(raw) {
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("sslmode") {
                check_sslmode_str(&v)?;
            }
        }
    } else {
        // Key-value libpq conninfo string (e.g. "host=... sslmode=verify-full").
        for token in raw.split_whitespace() {
            if let Some((k, v)) = token.split_once('=') {
                if k.eq_ignore_ascii_case("sslmode") {
                    check_sslmode_str(v.trim_matches('\''))?;
                }
            }
        }
    }
    Ok(())
}

impl PostgresTelemetryConfig {
    /// Build a [`PostgresTelemetryConfig`] from an explicit PostgreSQL URL or libpq conninfo
    /// string (e.g. `postgres://user:pass@host:5432/db?sslmode=disable`).
    pub fn from_url(url: &str) -> Result<Self, String> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err("postgres URL must not be empty".into());
        }
        check_url_sslmode(trimmed)?;
        let pg_config: Config = trimmed
            .parse()
            .map_err(|e| format!("invalid postgres URL: {e}"))?;
        if pg_config.get_ssl_mode() == SslMode::Require {
            return Err(
                "unsupported sslmode=require: telemetry-postgres uses NoTls; use sslmode=disable, prefer, or allow"
                    .into(),
            );
        }
        Ok(Self {
            pg_config,
            schema: DEFAULT_PG_SCHEMA.to_string(),
            table: DEFAULT_PG_TABLE.to_string(),
            connect_timeout: DEFAULT_PG_CONNECT_TIMEOUT,
            compression_after_days: Some(DEFAULT_PG_COMPRESSION_AFTER_DAYS),
            retention_days: Some(DEFAULT_PG_RETENTION_DAYS),
        })
    }

    /// Build a [`PostgresTelemetryConfig`] from the current process environment
    /// (`DATABASE_URL` if set and non-empty, otherwise `PGHOST`, `PGPORT`, `PGUSER`,
    /// `PGDATABASE`, `PGPASSWORD`, `PGSSLMODE`).
    pub fn from_env() -> Result<Self, String> {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Deterministic environment constructor for unit tests.
    pub fn from_env_with<F>(get_env: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(url) = get_env("DATABASE_URL").filter(|v| !v.trim().is_empty()) {
            return Self::from_url(&url);
        }

        let host = get_env("PGHOST")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                "neither DATABASE_URL nor PGHOST is set; pass --postgres-url or set DATABASE_URL / PGHOST"
                    .to_string()
            })?;

        let port: u16 = match get_env("PGPORT").filter(|v| !v.trim().is_empty()) {
            Some(raw) => raw
                .trim()
                .parse::<u16>()
                .map_err(|_| format!("invalid PGPORT {raw:?}: expected u16 port number"))?,
            None => 5432,
        };

        let ssl_mode = match get_env("PGSSLMODE") {
            Some(raw) => check_sslmode_str(&raw)?,
            None => SslMode::Prefer,
        };

        let mut pg_config = Config::new();
        pg_config.host(&host);
        pg_config.port(port);
        pg_config.ssl_mode(ssl_mode);

        if let Some(user) = get_env("PGUSER").filter(|v| !v.is_empty()) {
            pg_config.user(&user);
        }
        if let Some(dbname) = get_env("PGDATABASE").filter(|v| !v.is_empty()) {
            pg_config.dbname(&dbname);
        }
        if let Some(password) = get_env("PGPASSWORD") {
            if !password.is_empty() {
                pg_config.password(&password);
            }
        }

        Ok(Self {
            pg_config,
            schema: DEFAULT_PG_SCHEMA.to_string(),
            table: DEFAULT_PG_TABLE.to_string(),
            connect_timeout: DEFAULT_PG_CONNECT_TIMEOUT,
            compression_after_days: Some(DEFAULT_PG_COMPRESSION_AFTER_DAYS),
            retention_days: Some(DEFAULT_PG_RETENTION_DAYS),
        })
    }

    /// Validate schema/table identifiers and TLS constraints.
    pub fn validate(&self) -> Result<(), String> {
        validate_pg_ident(&self.schema)?;
        validate_pg_ident(&self.table)?;
        if self.pg_config.get_ssl_mode() == SslMode::Require {
            return Err(
                "unsupported sslmode=require: telemetry-postgres uses NoTls; use sslmode=disable, prefer, or allow"
                    .into(),
            );
        }
        Ok(())
    }

    fn effective_pg_config(&self) -> Config {
        let mut cfg = self.pg_config.clone();
        if cfg.get_connect_timeout().is_none() {
            cfg.connect_timeout(self.connect_timeout);
        }
        cfg
    }
}

/// Build the ordered list of idempotent DDL statements to initialize the schema, table,
/// indexes, TimescaleDB hypertable, compression policy, and retention policy.
///
/// TimescaleDB statements are wrapped in `DO $$ ... EXCEPTION WHEN OTHERS ... END $$;` blocks
/// so plain PostgreSQL instances without the `timescaledb` extension succeed cleanly.
pub fn build_init_sql(
    schema: &str,
    table: &str,
    compression_after_days: Option<u32>,
    retention_days: Option<u32>,
) -> Result<Vec<String>, String> {
    let schema = validate_pg_ident(schema)?;
    let table = validate_pg_ident(table)?;

    let mut stmts = Vec::with_capacity(7);

    // 1. Schema
    stmts.push(format!("CREATE SCHEMA IF NOT EXISTS {schema}"));

    // 2. Table (TimescaleDB requires the partition column `ts` in the PRIMARY KEY)
    stmts.push(format!(
        "CREATE TABLE IF NOT EXISTS {schema}.{table} (\n\
            ts TIMESTAMPTZ NOT NULL,\n\
            ts_ms BIGINT NOT NULL,\n\
            board_fp TEXT NOT NULL,\n\
            device_id TEXT NOT NULL,\n\
            wal_path TEXT NOT NULL,\n\
            writer TEXT NOT NULL,\n\
            seq BIGINT NOT NULL,\n\
            kind TEXT NOT NULL,\n\
            client TEXT NOT NULL,\n\
            client_version TEXT NOT NULL,\n\
            protocol_version INTEGER NOT NULL,\n\
            sync_health TEXT NOT NULL,\n\
            link_state TEXT NOT NULL,\n\
            write_block TEXT,\n\
            peers INTEGER NOT NULL,\n\
            conn_kind TEXT NOT NULL,\n\
            out_queue_len BIGINT NOT NULL,\n\
            out_queue_bytes BIGINT NOT NULL,\n\
            out_queue_bulk_bytes BIGINT NOT NULL,\n\
            out_queue_max_bytes BIGINT NOT NULL,\n\
            out_queue_buildup_pct DOUBLE PRECISION NOT NULL,\n\
            out_queue_shed_total BIGINT NOT NULL,\n\
            out_queue_coalesced_total BIGINT NOT NULL,\n\
            mesh_lagged_total BIGINT NOT NULL,\n\
            mesh_assembler_evicted_total BIGINT NOT NULL,\n\
            mesh_hello_sent_total BIGINT NOT NULL,\n\
            mesh_hello_diff_files_total BIGINT NOT NULL,\n\
            mesh_hello_diff_bytes_total BIGINT NOT NULL,\n\
            mesh_state_digest_sent_total BIGINT NOT NULL,\n\
            mesh_resync_req_sent_total BIGINT NOT NULL,\n\
            mesh_mismatch_resends_total BIGINT NOT NULL,\n\
            net_bytes_sent_total BIGINT NOT NULL,\n\
            net_bytes_recv_total BIGINT NOT NULL,\n\
            confirm_lag_ms BIGINT,\n\
            confirm_unconfirmed_paths BIGINT NOT NULL,\n\
            wal_bytes BIGINT,\n\
            wal_unconfirmed_bytes BIGINT,\n\
            wal_cap_bytes BIGINT,\n\
            wal_buildup_pct DOUBLE PRECISION,\n\
            wal_unconfirmed_pct DOUBLE PRECISION,\n\
            wal_segments BIGINT,\n\
            wal_pruned_total BIGINT,\n\
            wal_pruned_unconfirmed_total BIGINT,\n\
            PRIMARY KEY (ts, board_fp, device_id, wal_path, writer, seq)\n\
        )"
    ));

    // 3. Indexes
    stmts.push(format!(
        "CREATE INDEX IF NOT EXISTS idx_{table}_board_ts ON {schema}.{table} (board_fp, ts DESC)"
    ));
    stmts.push(format!(
        "CREATE INDEX IF NOT EXISTS idx_{table}_board_device_ts ON {schema}.{table} (board_fp, device_id, ts DESC)"
    ));

    // 4. TimescaleDB hypertable (graceful fallback on plain Postgres)
    stmts.push(format!(
        "DO $$ BEGIN \
            PERFORM create_hypertable('{schema}.{table}', 'ts', if_not_exists => TRUE); \
        EXCEPTION WHEN OTHERS THEN \
            RAISE NOTICE 'timescaledb create_hypertable skipped: %', SQLERRM; \
        END $$;"
    ));

    // 5. Optional TimescaleDB compression policy
    if let Some(days) = compression_after_days.filter(|&d| d > 0) {
        stmts.push(format!(
            "DO $$ BEGIN \
                ALTER TABLE {schema}.{table} SET (\
                    timescaledb.compress, \
                    timescaledb.compress_segmentby = 'board_fp, device_id', \
                    timescaledb.compress_orderby = 'ts DESC'\
                ); \
                PERFORM add_compression_policy('{schema}.{table}', INTERVAL '{days} days', if_not_exists => TRUE); \
            EXCEPTION WHEN OTHERS THEN \
                RAISE NOTICE 'timescaledb compression policy skipped: %', SQLERRM; \
            END $$;"
        ));
    }

    // 6. Optional TimescaleDB retention policy
    if let Some(days) = retention_days.filter(|&d| d > 0) {
        stmts.push(format!(
            "DO $$ BEGIN \
                PERFORM add_retention_policy('{schema}.{table}', INTERVAL '{days} days', if_not_exists => TRUE); \
            EXCEPTION WHEN OTHERS THEN \
                RAISE NOTICE 'timescaledb retention policy skipped: %', SQLERRM; \
            END $$;"
        ));
    }

    Ok(stmts)
}

fn build_insert_sql(schema: &str, table: &str) -> String {
    format!(
        "INSERT INTO {schema}.{table} (\n\
            ts, ts_ms, board_fp, device_id, wal_path, writer, seq,\n\
            kind, client, client_version, protocol_version,\n\
            sync_health, link_state, write_block, peers, conn_kind,\n\
            out_queue_len, out_queue_bytes, out_queue_bulk_bytes, out_queue_max_bytes,\n\
            out_queue_buildup_pct, out_queue_shed_total, out_queue_coalesced_total,\n\
            mesh_lagged_total, mesh_assembler_evicted_total, mesh_hello_sent_total,\n\
            mesh_hello_diff_files_total, mesh_hello_diff_bytes_total,\n\
            mesh_state_digest_sent_total, mesh_resync_req_sent_total, mesh_mismatch_resends_total,\n\
            net_bytes_sent_total, net_bytes_recv_total,\n\
            confirm_lag_ms, confirm_unconfirmed_paths,\n\
            wal_bytes, wal_unconfirmed_bytes, wal_cap_bytes,\n\
            wal_buildup_pct, wal_unconfirmed_pct, wal_segments,\n\
            wal_pruned_total, wal_pruned_unconfirmed_total\n\
        ) VALUES (\n\
            to_timestamp($1::double precision / 1000.0),\n\
            $1, $2, $3, $4, $5, $6,\n\
            $7, $8, $9, $10,\n\
            $11, $12, $13, $14, $15,\n\
            $16, $17, $18, $19,\n\
            $20, $21, $22,\n\
            $23, $24, $25,\n\
            $26, $27,\n\
            $28, $29, $30,\n\
            $31, $32,\n\
            $33, $34,\n\
            $35, $36, $37,\n\
            $38, $39, $40,\n\
            $41, $42\n\
        ) ON CONFLICT (ts, board_fp, device_id, wal_path, writer, seq) DO NOTHING"
    )
}

fn u64_to_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

fn usize_to_i64(v: usize) -> i64 {
    (v as u64).min(i64::MAX as u64) as i64
}

fn u32_to_i32(v: u32) -> i32 {
    v.min(i32::MAX as u32) as i32
}

fn usize_to_i32(v: usize) -> i32 {
    v.min(i32::MAX as usize) as i32
}

fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

fn kind_str(k: TelemetryKind) -> &'static str {
    match k {
        TelemetryKind::Periodic => "periodic",
        TelemetryKind::Anomaly => "anomaly",
    }
}

fn client_str(c: TelemetryClient) -> &'static str {
    match c {
        TelemetryClient::Native => "native",
        TelemetryClient::Web => "web",
        TelemetryClient::Server => "server",
    }
}

fn health_str(h: SyncHealthState) -> &'static str {
    match h {
        SyncHealthState::Synced => "synced",
        SyncHealthState::Offline => "offline",
        SyncHealthState::Held => "held",
        SyncHealthState::Stopped => "stopped",
        SyncHealthState::Unknown => "unknown",
    }
}

fn conn_kind_str(c: ConnKind) -> &'static str {
    match c {
        ConnKind::Direct => "direct",
        ConnKind::Relay => "relay",
        ConnKind::Unknown => "unknown",
    }
}

/// Typed row projection of a [`TelemetryRecord`] ready for PostgreSQL `INSERT` binding.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryRow {
    pub ts_ms: i64,
    pub board_fp: String,
    pub device_id: String,
    pub wal_path: String,
    pub writer: String,
    pub seq: i64,
    pub kind: &'static str,
    pub client: &'static str,
    pub client_version: String,
    pub protocol_version: i32,
    pub sync_health: &'static str,
    pub link_state: String,
    pub write_block: Option<String>,
    pub peers: i32,
    pub conn_kind: &'static str,
    pub out_queue_len: i64,
    pub out_queue_bytes: i64,
    pub out_queue_bulk_bytes: i64,
    pub out_queue_max_bytes: i64,
    pub out_queue_buildup_pct: f64,
    pub out_queue_shed_total: i64,
    pub out_queue_coalesced_total: i64,
    pub mesh_lagged_total: i64,
    pub mesh_assembler_evicted_total: i64,
    pub mesh_hello_sent_total: i64,
    pub mesh_hello_diff_files_total: i64,
    pub mesh_hello_diff_bytes_total: i64,
    pub mesh_state_digest_sent_total: i64,
    pub mesh_resync_req_sent_total: i64,
    pub mesh_mismatch_resends_total: i64,
    pub net_bytes_sent_total: i64,
    pub net_bytes_recv_total: i64,
    pub confirm_lag_ms: Option<i64>,
    pub confirm_unconfirmed_paths: i64,
    pub wal_bytes: Option<i64>,
    pub wal_unconfirmed_bytes: Option<i64>,
    pub wal_cap_bytes: Option<i64>,
    pub wal_buildup_pct: Option<f64>,
    pub wal_unconfirmed_pct: Option<f64>,
    pub wal_segments: Option<i64>,
    pub wal_pruned_total: Option<i64>,
    pub wal_pruned_unconfirmed_total: Option<i64>,
}

impl TelemetryRow {
    /// Convert a validated [`TelemetryRecord`] into a bindable [`TelemetryRow`].
    pub fn from_record(rec: &TelemetryRecord) -> Self {
        let s = &rec.snapshot;
        let wal = s.wal.as_ref();
        Self {
            ts_ms: u64_to_i64(s.ts_ms),
            board_fp: rec.board_fp.clone(),
            device_id: rec.device_id.clone(),
            wal_path: rec.wal_path.clone(),
            writer: rec.writer.clone(),
            seq: u64_to_i64(rec.seq),
            kind: kind_str(s.kind),
            client: client_str(s.client),
            client_version: s.client_version.clone(),
            protocol_version: u32_to_i32(s.protocol_version),
            sync_health: health_str(s.sync.health),
            link_state: s.sync.link_state.clone(),
            write_block: s.sync.write_block.clone(),
            peers: usize_to_i32(s.sync.peers),
            conn_kind: conn_kind_str(s.sync.conn_kind),
            out_queue_len: usize_to_i64(s.out_queue.len),
            out_queue_bytes: usize_to_i64(s.out_queue.bytes),
            out_queue_bulk_bytes: usize_to_i64(s.out_queue.bulk_bytes),
            out_queue_max_bytes: usize_to_i64(s.out_queue.max_bytes),
            out_queue_buildup_pct: sanitize_f64(s.out_queue.buildup_pct),
            out_queue_shed_total: u64_to_i64(s.out_queue.shed_total),
            out_queue_coalesced_total: u64_to_i64(s.out_queue.coalesced_total),
            mesh_lagged_total: u64_to_i64(s.mesh.lagged_total),
            mesh_assembler_evicted_total: u64_to_i64(s.mesh.assembler_evicted_total),
            mesh_hello_sent_total: u64_to_i64(s.mesh.hello_sent_total),
            mesh_hello_diff_files_total: u64_to_i64(s.mesh.hello_diff_files_total),
            mesh_hello_diff_bytes_total: u64_to_i64(s.mesh.hello_diff_bytes_total),
            mesh_state_digest_sent_total: u64_to_i64(s.mesh.state_digest_sent_total),
            mesh_resync_req_sent_total: u64_to_i64(s.mesh.resync_req_sent_total),
            mesh_mismatch_resends_total: u64_to_i64(s.mesh.mismatch_resends_total),
            net_bytes_sent_total: u64_to_i64(s.net.bytes_sent_total),
            net_bytes_recv_total: u64_to_i64(s.net.bytes_recv_total),
            confirm_lag_ms: s.confirm.lag_ms.map(u64_to_i64),
            confirm_unconfirmed_paths: usize_to_i64(s.confirm.unconfirmed_paths),
            wal_bytes: wal.map(|w| u64_to_i64(w.bytes)),
            wal_unconfirmed_bytes: wal.map(|w| u64_to_i64(w.unconfirmed_bytes)),
            wal_cap_bytes: wal.map(|w| u64_to_i64(w.cap_bytes)),
            wal_buildup_pct: wal.map(|w| sanitize_f64(w.buildup_pct)),
            wal_unconfirmed_pct: wal.map(|w| sanitize_f64(w.unconfirmed_pct)),
            wal_segments: wal.map(|w| usize_to_i64(w.segments)),
            wal_pruned_total: wal.map(|w| u64_to_i64(w.pruned_total)),
            wal_pruned_unconfirmed_total: wal.map(|w| u64_to_i64(w.pruned_unconfirmed_total)),
        }
    }
}

/// Synchronous PostgreSQL / TimescaleDB [`TelemetrySink`].
///
/// Designed to be driven from a blocking worker thread (e.g. `TelemetryCollector`'s
/// `spawn_blocking` ingest loop) so database I/O never stalls the async mesh reactor.
pub struct PostgresTelemetrySink {
    config: PostgresTelemetryConfig,
    insert_sql: String,
    client: Option<Client>,
    schema_ready: bool,
}

impl PostgresTelemetrySink {
    /// Validate configuration, connect immediately, and run idempotent schema initialization.
    pub fn connect(config: PostgresTelemetryConfig) -> Result<Self, String> {
        let mut sink = Self::new_lazy(config)?;
        sink.ensure_schema()?;
        Ok(sink)
    }

    /// Validate configuration and defer connecting / schema initialization until the first
    /// [`Self::ensure_schema`] or [`TelemetrySink::ingest`] call.
    pub fn new_lazy(config: PostgresTelemetryConfig) -> Result<Self, String> {
        config.validate()?;
        let insert_sql = build_insert_sql(&config.schema, &config.table);
        Ok(Self {
            config,
            insert_sql,
            client: None,
            schema_ready: false,
        })
    }

    /// Access the sink configuration.
    pub fn config(&self) -> &PostgresTelemetryConfig {
        &self.config
    }

    fn reset_connection(&mut self) {
        self.client = None;
        self.schema_ready = false;
    }

    fn ensure_connected(&mut self) -> Result<&mut Client, String> {
        if self.client.is_none() {
            let pg_cfg = self.config.effective_pg_config();
            let client = pg_cfg
                .connect(NoTls)
                .map_err(|e| format!("postgres connect failed: {e}"))?;
            self.client = Some(client);
            self.schema_ready = false;
        }
        Ok(self.client.as_mut().expect("client just connected"))
    }

    /// Ensure the connection is live and all idempotent schema/table/hypertable DDL statements
    /// have been applied.
    pub fn ensure_schema(&mut self) -> Result<(), String> {
        if self.client.is_some() && self.schema_ready {
            return Ok(());
        }
        let stmts = build_init_sql(
            &self.config.schema,
            &self.config.table,
            self.config.compression_after_days,
            self.config.retention_days,
        )?;
        let res = (|| -> Result<(), String> {
            let client = self.ensure_connected()?;
            for stmt in &stmts {
                client
                    .batch_execute(stmt)
                    .map_err(|e| format!("postgres init DDL failed: {e}"))?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            self.reset_connection();
            return Err(e);
        }
        self.schema_ready = true;
        Ok(())
    }
}

impl TelemetrySink for PostgresTelemetrySink {
    fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String> {
        self.ensure_schema()?;
        if batch.is_empty() {
            return Ok(());
        }
        let insert_sql = self.insert_sql.clone();
        let res = (|| -> Result<(), String> {
            let client = self
                .client
                .as_mut()
                .ok_or_else(|| "postgres client missing after ensure_schema".to_string())?;
            let mut tx = client
                .transaction()
                .map_err(|e| format!("postgres begin transaction failed: {e}"))?;
            let stmt = tx
                .prepare(&insert_sql)
                .map_err(|e| format!("postgres prepare insert failed: {e}"))?;

            for rec in batch {
                let row = TelemetryRow::from_record(rec);
                let params: [&(dyn ToSql + Sync); 42] = [
                    &row.ts_ms,
                    &row.board_fp,
                    &row.device_id,
                    &row.wal_path,
                    &row.writer,
                    &row.seq,
                    &row.kind,
                    &row.client,
                    &row.client_version,
                    &row.protocol_version,
                    &row.sync_health,
                    &row.link_state,
                    &row.write_block,
                    &row.peers,
                    &row.conn_kind,
                    &row.out_queue_len,
                    &row.out_queue_bytes,
                    &row.out_queue_bulk_bytes,
                    &row.out_queue_max_bytes,
                    &row.out_queue_buildup_pct,
                    &row.out_queue_shed_total,
                    &row.out_queue_coalesced_total,
                    &row.mesh_lagged_total,
                    &row.mesh_assembler_evicted_total,
                    &row.mesh_hello_sent_total,
                    &row.mesh_hello_diff_files_total,
                    &row.mesh_hello_diff_bytes_total,
                    &row.mesh_state_digest_sent_total,
                    &row.mesh_resync_req_sent_total,
                    &row.mesh_mismatch_resends_total,
                    &row.net_bytes_sent_total,
                    &row.net_bytes_recv_total,
                    &row.confirm_lag_ms,
                    &row.confirm_unconfirmed_paths,
                    &row.wal_bytes,
                    &row.wal_unconfirmed_bytes,
                    &row.wal_cap_bytes,
                    &row.wal_buildup_pct,
                    &row.wal_unconfirmed_pct,
                    &row.wal_segments,
                    &row.wal_pruned_total,
                    &row.wal_pruned_unconfirmed_total,
                ];
                tx.execute(&stmt, &params)
                    .map_err(|e| format!("postgres insert telemetry row failed: {e}"))?;
            }

            tx.commit()
                .map_err(|e| format!("postgres commit failed: {e}"))?;
            Ok(())
        })();

        if let Err(e) = res {
            self.reset_connection();
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use riftpipe_core::sync::telemetry::{
        ConfirmLagStats, MeshTelemetryStats, NetTelemetryStats, OutQueueStats, SyncStateSnapshot,
        SyncTelemetrySnapshot, WalTelemetryStats, TELEMETRY_SCHEMA_VERSION,
    };

    #[test]
    fn validate_pg_ident_accepts_valid_and_rejects_invalid() {
        for good in ["a", "_a", "riftpipe", "telemetry_snapshots", "t_123_abc"] {
            assert_eq!(validate_pg_ident(good).unwrap(), good);
        }
        let max_len = "a".repeat(63);
        assert_eq!(validate_pg_ident(&max_len).unwrap(), max_len);

        let too_long = "a".repeat(64);
        for bad in [
            "",
            "1abc",
            "Upper",
            "rift-pipe",
            "rift.pipe",
            "a; DROP TABLE x;",
            "rift pipe",
            &too_long,
        ] {
            assert!(
                validate_pg_ident(bad).is_err(),
                "expected invalid identifier: {bad:?}"
            );
        }
    }

    #[test]
    fn build_init_sql_has_ts_in_pk_indexes_and_timescaledb_fallbacks() {
        let stmts = build_init_sql("riftpipe", "telemetry_snapshots", Some(7), Some(90)).unwrap();
        assert_eq!(stmts.len(), 7);
        assert_eq!(stmts[0], "CREATE SCHEMA IF NOT EXISTS riftpipe");
        assert!(stmts[1].contains("CREATE TABLE IF NOT EXISTS riftpipe.telemetry_snapshots"));
        assert!(
            stmts[1].contains("PRIMARY KEY (ts, board_fp, device_id, wal_path, writer, seq)"),
            "TimescaleDB requires ts in PRIMARY KEY"
        );
        assert_eq!(
            stmts[2],
            "CREATE INDEX IF NOT EXISTS idx_telemetry_snapshots_board_ts ON riftpipe.telemetry_snapshots (board_fp, ts DESC)"
        );
        assert_eq!(
            stmts[3],
            "CREATE INDEX IF NOT EXISTS idx_telemetry_snapshots_board_device_ts ON riftpipe.telemetry_snapshots (board_fp, device_id, ts DESC)"
        );
        assert!(stmts[4].contains("create_hypertable('riftpipe.telemetry_snapshots', 'ts'"));
        assert!(stmts[4].contains("EXCEPTION WHEN OTHERS"));
        assert!(stmts[5].contains("timescaledb.compress_segmentby = 'board_fp, device_id'"));
        assert!(stmts[5].contains("timescaledb.compress_orderby = 'ts DESC'"));
        assert!(stmts[5].contains("INTERVAL '7 days'"));
        assert!(stmts[5].contains("EXCEPTION WHEN OTHERS"));
        assert!(stmts[6].contains("add_retention_policy('riftpipe.telemetry_snapshots', INTERVAL '90 days'"));
        assert!(stmts[6].contains("EXCEPTION WHEN OTHERS"));

        // Optional policies omitted when None.
        let minimal = build_init_sql("custom_s", "custom_t", None, None).unwrap();
        assert_eq!(minimal.len(), 5);
        assert!(minimal[0].contains("custom_s"));
        assert!(minimal[1].contains("custom_s.custom_t"));

        // Invalid identifiers rejected.
        assert!(build_init_sql("BadSchema", "telemetry_snapshots", None, None).is_err());
        assert!(build_init_sql("riftpipe", "bad-table", None, None).is_err());
    }

    #[test]
    fn config_parses_env_url_special_passwords_and_rejects_tls_require() {
        // 1. Standard PG* env vars with special characters in password.
        let mut env = HashMap::new();
        env.insert("PGHOST", "db.internal");
        env.insert("PGPORT", "5433");
        env.insert("PGUSER", "collector");
        env.insert("PGDATABASE", "metrics");
        env.insert("PGPASSWORD", "p@ss:w/rd#100%?&=!");
        env.insert("PGSSLMODE", "disable");

        let cfg = PostgresTelemetryConfig::from_env_with(|k| env.get(k).map(|s| s.to_string()))
            .expect("PG* env config");
        assert_eq!(cfg.schema, DEFAULT_PG_SCHEMA);
        assert_eq!(cfg.table, DEFAULT_PG_TABLE);
        assert_eq!(cfg.connect_timeout, DEFAULT_PG_CONNECT_TIMEOUT);
        assert_eq!(cfg.compression_after_days, Some(7));
        assert_eq!(cfg.retention_days, Some(90));
        // Debug must never leak password.
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("p@ss:w/rd"), "Debug leaked password: {dbg}");

        // 2. PGSSLMODE=prefer and allow are accepted.
        for ok_mode in ["prefer", "allow", "disable", ""] {
            env.insert("PGSSLMODE", ok_mode);
            assert!(
                PostgresTelemetryConfig::from_env_with(|k| env.get(k).map(|s| s.to_string()))
                    .is_ok(),
                "expected ok for PGSSLMODE={ok_mode:?}"
            );
        }

        // 3. PGSSLMODE=require/verify-ca/verify-full rejected clearly.
        for bad_mode in ["require", "verify-ca", "verify-full"] {
            env.insert("PGSSLMODE", bad_mode);
            let err =
                PostgresTelemetryConfig::from_env_with(|k| env.get(k).map(|s| s.to_string()))
                    .unwrap_err();
            assert!(err.contains("NoTls"), "err for {bad_mode}: {err}");
        }

        // 4. DATABASE_URL takes precedence over PG*.
        env.insert("PGSSLMODE", "disable");
        env.insert(
            "DATABASE_URL",
            "postgres://u:pw@127.0.0.1:5432/telemetry?sslmode=disable",
        );
        assert!(
            PostgresTelemetryConfig::from_env_with(|k| env.get(k).map(|s| s.to_string())).is_ok()
        );

        // 5. URL with sslmode=require or verify-full rejected.
        assert!(
            PostgresTelemetryConfig::from_url("postgres://u:pw@127.0.0.1:5432/db?sslmode=require")
                .is_err()
        );
        assert!(
            PostgresTelemetryConfig::from_url(
                "postgres://u:pw@127.0.0.1:5432/db?sslmode=verify-full"
            )
            .is_err()
        );

        // 6. Missing DATABASE_URL and PGHOST fails clearly.
        let empty: HashMap<&str, &str> = HashMap::new();
        assert!(
            PostgresTelemetryConfig::from_env_with(|k| empty.get(k).map(|s| s.to_string()))
                .is_err()
        );
    }

    #[test]
    fn telemetry_row_maps_all_fields_including_nullables() {
        let snap_full = SyncTelemetrySnapshot {
            v: TELEMETRY_SCHEMA_VERSION,
            kind: TelemetryKind::Anomaly,
            ts_ms: 1_766_000_015_000,
            board_fp: "a1b2c3d4".into(),
            device_id: "9f8e7d6c5b4a3210".into(),
            client: TelemetryClient::Web,
            client_version: "0.1.22".into(),
            protocol_version: 10,
            sync: SyncStateSnapshot {
                health: SyncHealthState::Held,
                link_state: "connected".into(),
                write_block: Some("view-only".into()),
                peers: 3,
                conn_kind: ConnKind::Relay,
            },
            out_queue: OutQueueStats {
                len: 4,
                bytes: 2048,
                bulk_bytes: 1024,
                max_bytes: 4_194_304,
                buildup_pct: 0.048828125,
                shed_total: 2,
                coalesced_total: 9,
            },
            mesh: MeshTelemetryStats {
                lagged_total: 1,
                assembler_evicted_total: 2,
                hello_sent_total: 3,
                hello_diff_files_total: 4,
                hello_diff_bytes_total: 5_000,
                state_digest_sent_total: 6,
                resync_req_sent_total: 7,
                mismatch_resends_total: 8,
            },
            net: NetTelemetryStats {
                bytes_sent_total: 100_000,
                bytes_recv_total: 200_000,
            },
            confirm: ConfirmLagStats {
                lag_ms: Some(350),
                unconfirmed_paths: 2,
            },
            wal: Some(WalTelemetryStats::new(512, 128, 1024, 3, 5, 1)),
        };

        let rec = TelemetryRecord {
            board_fp: "a1b2c3d4".into(),
            device_id: "9f8e7d6c5b4a3210".into(),
            wal_path: "metrics/a1b2c3d4/9f8e7d6c5b4a3210/2026-12-20.0000.wal".into(),
            writer: "9f8e7d6c5b4a3210".into(),
            seq: 42,
            prefix_hash: "ab".repeat(32),
            snapshot: snap_full,
        };

        let row = TelemetryRow::from_record(&rec);
        assert_eq!(row.ts_ms, 1_766_000_015_000);
        assert_eq!(row.board_fp, "a1b2c3d4");
        assert_eq!(row.device_id, "9f8e7d6c5b4a3210");
        assert_eq!(row.seq, 42);
        assert_eq!(row.kind, "anomaly");
        assert_eq!(row.client, "web");
        assert_eq!(row.client_version, "0.1.22");
        assert_eq!(row.protocol_version, 10);
        assert_eq!(row.sync_health, "held");
        assert_eq!(row.link_state, "connected");
        assert_eq!(row.write_block.as_deref(), Some("view-only"));
        assert_eq!(row.peers, 3);
        assert_eq!(row.conn_kind, "relay");
        assert_eq!(row.out_queue_len, 4);
        assert_eq!(row.out_queue_bytes, 2048);
        assert_eq!(row.out_queue_bulk_bytes, 1024);
        assert_eq!(row.out_queue_max_bytes, 4_194_304);
        assert_eq!(row.out_queue_shed_total, 2);
        assert_eq!(row.out_queue_coalesced_total, 9);
        assert_eq!(row.mesh_lagged_total, 1);
        assert_eq!(row.mesh_assembler_evicted_total, 2);
        assert_eq!(row.mesh_hello_sent_total, 3);
        assert_eq!(row.mesh_hello_diff_files_total, 4);
        assert_eq!(row.mesh_hello_diff_bytes_total, 5_000);
        assert_eq!(row.mesh_state_digest_sent_total, 6);
        assert_eq!(row.mesh_resync_req_sent_total, 7);
        assert_eq!(row.mesh_mismatch_resends_total, 8);
        assert_eq!(row.net_bytes_sent_total, 100_000);
        assert_eq!(row.net_bytes_recv_total, 200_000);
        assert_eq!(row.confirm_lag_ms, Some(350));
        assert_eq!(row.confirm_unconfirmed_paths, 2);
        assert_eq!(row.wal_bytes, Some(512));
        assert_eq!(row.wal_unconfirmed_bytes, Some(128));
        assert_eq!(row.wal_cap_bytes, Some(1024));
        assert_eq!(row.wal_buildup_pct, Some(50.0));
        assert_eq!(row.wal_unconfirmed_pct, Some(12.5));
        assert_eq!(row.wal_segments, Some(3));
        assert_eq!(row.wal_pruned_total, Some(5));
        assert_eq!(row.wal_pruned_unconfirmed_total, Some(1));

        // Nullable fields when absent.
        let mut rec_null = rec.clone();
        rec_null.snapshot.sync.write_block = None;
        rec_null.snapshot.confirm.lag_ms = None;
        rec_null.snapshot.wal = None;
        let row_null = TelemetryRow::from_record(&rec_null);
        assert_eq!(row_null.write_block, None);
        assert_eq!(row_null.confirm_lag_ms, None);
        assert_eq!(row_null.wal_bytes, None);
        assert_eq!(row_null.wal_unconfirmed_bytes, None);
        assert_eq!(row_null.wal_cap_bytes, None);
        assert_eq!(row_null.wal_buildup_pct, None);
        assert_eq!(row_null.wal_unconfirmed_pct, None);
        assert_eq!(row_null.wal_segments, None);
        assert_eq!(row_null.wal_pruned_total, None);
        assert_eq!(row_null.wal_pruned_unconfirmed_total, None);
    }
}
