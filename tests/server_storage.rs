use std::collections::{BTreeSet, HashMap};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use data_encoding::HEXLOWER;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Method;
use sha2::{Digest, Sha256};

use riftpipe::server::bundle::{
    bundle_key, head_key, load_or_create_identity, meta_key, BoardBundleV1, BoardMetaV1,
    BoardStore, BundleError, StorageCrypto, FORMAT_V1, IDENTITY_KEY, MAX_BUNDLE_COMPRESSED,
    MAX_IDENTITY_COMPRESSED, MAX_META_COMPRESSED, MAX_META_DECODED,
};
use riftpipe::server::storage::{LocalDirStorage, S3Config, S3Storage, Storage};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{AccessMode, EpochBook};
use riftpipe_core::sync::head;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role, TrustEntry, TrustLog};
use riftpipe_core::security::keywrap::ClientEncKey;
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::{is_wal_path, DurableKind, DurablePath, Syncer};

type HmacSha256 = Hmac<Sha256>;

fn empty_meta(
    board: &BoardSecret,
    meta_gen: u64,
    trust: Vec<TrustEntry>,
    claimed: bool,
) -> BoardMetaV1 {
    BoardMetaV1 {
        format: FORMAT_V1,
        topic: board.topic(),
        meta_gen,
        min_bundle_gen: 0,
        claimed,
        auth_caught_up: claimed,
        seed_device_id: None,
        last_member_wake_ms: 0,
        last_link_wake_ms: 0,
        trust,
    }
}

fn empty_bundle(
    board: &BoardSecret,
    bundle_gen: u64,
    trust: Vec<TrustEntry>,
    claimed: bool,
) -> BoardBundleV1 {
    BoardBundleV1 {
        format: FORMAT_V1,
        topic: board.topic(),
        bundle_gen,
        board: *board,
        claimed,
        auth_caught_up: claimed,
        inbox_overflow: false,
        durable_paths: Vec::new(),
        files: Vec::new(),
        trust,
        epochs: Vec::new(),
        pending_requests: Vec::new(),
        peers: Vec::new(),
    }
}

fn restore_syncer_for_test(
    durable_paths: &[DurablePath],
    files: &[(String, Vec<u8>)],
    now_ms: u64,
) -> Syncer {
    let mut syncer = Syncer::new("test-observer");
    let file_map: HashMap<&str, &[u8]> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    for rec in durable_paths {
        if matches!(
            rec.kind,
            DurableKind::Text { .. } | DurableKind::TextReborn { .. }
        ) {
            let _ = syncer.import_committed_text(rec);
        } else {
            let file = file_map.get(rec.path.as_str()).copied();
            syncer.restore(rec.clone(), file, now_ms);
        }
    }
    for (path, bytes) in files {
        if is_wal_path(path) {
            syncer.wal_observe(path, &String::from_utf8_lossy(bytes));
        }
    }
    syncer
}

async fn run_full_storage_suite(storage: Arc<dyn Storage>, label: &str) {
    let crypto = StorageCrypto::new([0x42; 32], None);

    // 1. Atomic server/identity.enc first-boot race (`If-None-Match: *`).
    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = storage.clone();
        let c = crypto.clone();
        handles.push(tokio::spawn(async move {
            load_or_create_identity(s.as_ref(), &c).await
        }));
    }
    let mut identities = Vec::new();
    for h in handles {
        identities.push(h.await.expect("identity task join").expect("identity ok"));
    }
    for (id, etag) in &identities[1..] {
        assert_eq!(
            id, &identities[0].0,
            "{label}: concurrent boot identity mismatch"
        );
        assert_eq!(
            etag, &identities[0].1,
            "{label}: concurrent boot etag mismatch"
        );
    }

    // 2. Wrong-key and cross-object swap AAD rejection + key rotation.
    let board_a = BoardSecret::Legacy([0x11; 32]);
    let board_b = BoardSecret::Legacy([0x22; 32]);
    let meta_a = empty_meta(&board_a, 1, Vec::new(), false);
    let sealed_a = crypto
        .seal(
            &meta_key(&board_a.topic()),
            &meta_a,
            MAX_META_DECODED,
            MAX_META_COMPRESSED,
        )
        .expect("seal meta_a");
    let wrong_crypto = StorageCrypto::new([0x99; 32], None);
    assert!(
        matches!(
            wrong_crypto.open::<BoardMetaV1>(
                &meta_key(&board_a.topic()),
                &sealed_a,
                MAX_META_DECODED
            ),
            Err(BundleError::Crypto(_))
        ),
        "{label}: wrong key must be rejected"
    );
    storage
        .put_if_absent(&meta_key(&board_b.topic()), sealed_a.clone())
        .await
        .expect("plant swapped meta");
    let swap_store = BoardStore::new(storage.clone(), crypto.clone());
    assert!(
        matches!(
            swap_store.load_meta(&board_b).await,
            Err(BundleError::Crypto(_))
        ),
        "{label}: cross-object AAD swap must be rejected"
    );
    storage
        .delete(&meta_key(&board_b.topic()))
        .await
        .expect("cleanup swapped meta");

    let rotated_crypto = StorageCrypto::new([0x55; 32], Some([0x42; 32]));
    let (id_via_prev, _) = load_or_create_identity(storage.as_ref(), &rotated_crypto)
        .await
        .expect("open existing identity via SERVER_STORAGE_KEY_PREV");
    assert_eq!(id_via_prev, identities[0].0);
    let identity_obj = storage
        .get(IDENTITY_KEY, 16 * 1024)
        .await
        .expect("read identity raw");
    let resealed_id = rotated_crypto
        .seal(IDENTITY_KEY, &id_via_prev, 64 * 1024, MAX_IDENTITY_COMPRESSED)
        .expect("reseal under new primary");
    storage
        .put_if_match(IDENTITY_KEY, resealed_id, &identity_obj.etag)
        .await
        .expect("rotate identity");
    let new_only = StorageCrypto::new([0x55; 32], None);
    let (id_new_only, _) = load_or_create_identity(storage.as_ref(), &new_only)
        .await
        .expect("open rotated identity with primary only");
    assert_eq!(id_new_only, identities[0].0);

    // 3. `If-Match` concurrent writer CRDT merge converging both edits.
    let store_a = BoardStore::new(storage.clone(), crypto.clone());
    let store_b = BoardStore::new(storage.clone(), crypto.clone());
    let server_key = DeviceKey::from_seed(&[10; 32]);
    let enc_key = ClientEncKey::from_seed(&server_key.seed());

    let mut seed_syncer = Syncer::new("seed");
    seed_syncer.local_text("board.md", "seed\n").unwrap();
    let mut seed_bundle = empty_bundle(&board_a, 0, Vec::new(), false);
    seed_bundle.durable_paths = seed_syncer.all_durable();
    seed_bundle.files = seed_syncer.materialize_files();

    let seeded = store_a
        .commit_state(
            &board_a,
            &server_key,
            empty_meta(&board_a, 0, Vec::new(), false),
            None,
            Some((seed_bundle, None)),
            true,
            1_000,
        )
        .await
        .expect("seed commit");
    assert_eq!(seeded.meta.meta_gen, 1);
    assert_eq!(seeded.bundle.as_ref().unwrap().bundle_gen, 1);

    let seeded_bundle = seeded.bundle.clone().unwrap();
    let mut sync_a =
        restore_syncer_for_test(&seeded_bundle.durable_paths, &seeded_bundle.files, 1_100);
    sync_a.local_text("alpha.md", "from-alpha\n").unwrap();
    let mut bundle_a = seeded_bundle.clone();
    bundle_a.durable_paths = sync_a.all_durable();
    bundle_a.files = sync_a.materialize_files();

    let mut sync_b =
        restore_syncer_for_test(&seeded_bundle.durable_paths, &seeded_bundle.files, 1_200);
    sync_b.local_text("beta.md", "from-beta\n").unwrap();
    let mut bundle_b = seeded_bundle;
    bundle_b.durable_paths = sync_b.all_durable();
    bundle_b.files = sync_b.materialize_files();

    let commit_a = store_a
        .commit_state(
            &board_a,
            &server_key,
            seeded.meta.clone(),
            Some(seeded.meta_etag.clone()),
            Some((bundle_a, seeded.bundle_etag.clone())),
            true,
            1_100,
        )
        .await
        .expect("writer A commit");
    assert_eq!(commit_a.meta.meta_gen, 2);
    assert_eq!(commit_a.bundle.as_ref().unwrap().bundle_gen, 2);

    let commit_b = store_b
        .commit_state(
            &board_a,
            &server_key,
            seeded.meta,
            Some(seeded.meta_etag),
            Some((bundle_b, seeded.bundle_etag)),
            true,
            1_200,
        )
        .await
        .expect("writer B merge retry commit");
    assert_eq!(commit_b.meta.meta_gen, 3);
    assert_eq!(commit_b.meta.min_bundle_gen, 3);
    assert_eq!(commit_b.bundle.as_ref().unwrap().bundle_gen, 3);

    let cold_reader = BoardStore::new(storage.clone(), crypto.clone());
    let (loaded_meta, loaded_meta_etag) = cold_reader
        .load_meta(&board_a)
        .await
        .expect("cold load_meta");
    let (loaded_bundle, _) = cold_reader
        .load_bundle(&board_a, &loaded_meta, &enc_key)
        .await
        .expect("cold load_bundle");
    let merged_sync =
        restore_syncer_for_test(&loaded_bundle.durable_paths, &loaded_bundle.files, 1_300);
    let paths: BTreeSet<String> = merged_sync
        .all_durable()
        .into_iter()
        .map(|d| d.path)
        .collect();
    assert!(paths.contains("board.md"), "{label}: missing board.md");
    assert!(paths.contains("alpha.md"), "{label}: missing alpha.md");
    assert!(paths.contains("beta.md"), "{label}: missing beta.md");

    // 4. `no_peer` cooldown persistence without bundle or head rewrite.
    let bkey = bundle_key(&board_a.topic());
    let hkey = head_key(&board_a);
    let bundle_before = storage
        .get(&bkey, MAX_BUNDLE_COMPRESSED)
        .await
        .expect("bundle before cooldown");
    let head_before = storage
        .get(&hkey, 1024)
        .await
        .expect("head before cooldown");

    let mut cooldown_meta = loaded_meta;
    cooldown_meta.last_link_wake_ms = 9_999;
    let cooldown_res = store_b
        .commit_state(
            &board_a,
            &server_key,
            cooldown_meta,
            Some(loaded_meta_etag),
            None,
            false,
            9_999,
        )
        .await
        .expect("cooldown meta commit");
    assert_eq!(cooldown_res.meta.meta_gen, 4);
    assert_eq!(cooldown_res.meta.min_bundle_gen, 3);
    assert_eq!(cooldown_res.meta.last_link_wake_ms, 9_999);
    assert!(cooldown_res.bundle.is_none());
    assert!(cooldown_res.head_id_hex.is_none());
    let bundle_after = storage
        .get(&bkey, MAX_BUNDLE_COMPRESSED)
        .await
        .expect("bundle after cooldown");
    let head_after = storage.get(&hkey, 1024).await.expect("head after cooldown");
    assert_eq!(bundle_before.etag, bundle_after.etag);
    assert_eq!(head_before.etag, head_after.etag);

    // 5. `bundle_gen < min_bundle_gen` rollback failure.
    let stale_bundle = empty_bundle(&board_a, 2, Vec::new(), false);
    let stale_sealed = crypto
        .seal(
            &bkey,
            &stale_bundle,
            riftpipe::server::bundle::MAX_BUNDLE_DECODED,
            MAX_BUNDLE_COMPRESSED,
        )
        .expect("seal stale bundle");
    storage
        .put_if_match(&bkey, stale_sealed, &bundle_after.etag)
        .await
        .expect("plant stale bundle");
    let rollback_checker = BoardStore::new(storage.clone(), crypto.clone());
    let (meta_for_rollback, _) = rollback_checker
        .load_meta(&board_a)
        .await
        .expect("load meta for rollback check");
    assert!(
        matches!(
            rollback_checker
                .load_bundle(&board_a, &meta_for_rollback, &enc_key)
                .await,
            Err(BundleError::Rollback(_))
        ),
        "{label}: bundle_gen < min_bundle_gen must fail closed"
    );

    // 6. Public 161-byte Restricted head object: revoked peer can open `HeadOuter`
    //    but cannot decrypt `state_box` after epoch rotation.
    let restricted_board = BoardSecret::Legacy([0x33; 32]);
    let admin = DeviceKey::from_seed(&[1; 32]);
    let member = DeviceKey::from_seed(&[2; 32]);
    let r_server_key = DeviceKey::from_seed(&[3; 32]);

    let mut trust_log = TrustLog::new();
    trust_log.set_board(BoardBinding::from_secret(&restricted_board));
    let mut trust_entries = vec![
        admin.genesis(),
        admin.set_access(AccessMode::Restricted, 1, [0x01; 16]),
        admin.grant(member.id(), Role::Member, [0x02; 16]),
        admin.grant(r_server_key.id(), Role::Member, [0x03; 16]),
    ];
    for entry in &trust_entries {
        assert!(trust_log.apply(entry.clone()));
    }

    let mut admin_epochs = EpochBook::new(&admin);
    assert!(admin_epochs.learn_request(&JoinRequest::create(&member, "member")));
    assert!(admin_epochs.learn_request(&JoinRequest::create(&r_server_key, "server")));
    let m1 = admin_epochs.maintain(&admin, &trust_log);
    assert!(m1.rotated.is_some());
    let mut announces = m1.announces;

    let mut r_syncer = Syncer::new("admin");
    r_syncer
        .local_text("restricted.md", "epoch-1-secret\n")
        .unwrap();
    let mut r_bundle = empty_bundle(&restricted_board, 0, trust_entries.clone(), true);
    r_bundle.durable_paths = r_syncer.all_durable();
    r_bundle.files = r_syncer.materialize_files();
    r_bundle.epochs = announces.clone();

    let r_store = BoardStore::new(storage.clone(), crypto);
    let r_commit1 = r_store
        .commit_state(
            &restricted_board,
            &r_server_key,
            empty_meta(&restricted_board, 0, trust_entries.clone(), true),
            None,
            Some((r_bundle, None)),
            true,
            20_000,
        )
        .await
        .expect("restricted epoch 1 commit");

    let r_hkey = head_key(&restricted_board);
    let r_head1 = storage.get(&r_hkey, 1024).await.expect("get head 1");
    assert_eq!(r_head1.bytes.len(), head::HEAD_BLOB_LEN);
    let outer1 = head::open_head_outer(&restricted_board, &r_head1.bytes).expect("open outer1");

    let mut member_epochs = EpochBook::new(&member);
    for a in &announces {
        member_epochs.ingest(a.clone(), &trust_log);
    }
    let state1 = head::open_head_state(
        &restricted_board,
        AccessMode::Restricted,
        &outer1,
        &member_epochs,
    )
    .expect("member opens epoch 1 state");
    assert_eq!(state1.updated_ms, 20_000);

    let revoke = admin.revoke(member.id(), [0x04; 16]);
    assert!(trust_log.apply(revoke.clone()));
    trust_entries.push(revoke);
    let m2 = admin_epochs.maintain(&admin, &trust_log);
    assert!(m2.rotated.is_some());
    announces.extend(m2.announces);

    let mut r_bundle2 = r_commit1.bundle.unwrap();
    r_bundle2.trust = trust_entries;
    r_bundle2.epochs = announces.clone();
    r_store
        .commit_state(
            &restricted_board,
            &r_server_key,
            r_commit1.meta,
            Some(r_commit1.meta_etag),
            Some((r_bundle2, r_commit1.bundle_etag)),
            true,
            30_000,
        )
        .await
        .expect("restricted epoch 2 commit");

    let r_head2 = storage.get(&r_hkey, 1024).await.expect("get head 2");
    assert_eq!(r_head2.bytes.len(), head::HEAD_BLOB_LEN);
    let outer2 = head::open_head_outer(&restricted_board, &r_head2.bytes)
        .expect("revoked peer still opens HeadOuter");
    assert_ne!(outer2.epoch_id, outer1.epoch_id);
    for a in &announces {
        member_epochs.ingest(a.clone(), &trust_log);
    }
    assert!(
        head::open_head_state(
            &restricted_board,
            AccessMode::Restricted,
            &outer2,
            &member_epochs
        )
        .is_none(),
        "{label}: revoked member must not decrypt rotated Restricted state_box"
    );
    assert!(
        head::open_head_state(
            &restricted_board,
            AccessMode::Restricted,
            &outer2,
            &admin_epochs
        )
        .is_some(),
        "{label}: admin must decrypt rotated Restricted state_box"
    );
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "riftpipe-integ-{name}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn local_dir_storage_integration_suite() {
    let dir = temp_dir("localdir");
    let storage: Arc<dyn Storage> = Arc::new(LocalDirStorage::new(&dir).unwrap());
    run_full_storage_suite(storage, "LocalDirStorage").await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone)]
struct StubObject {
    bytes: Vec<u8>,
    etag: String,
    content_type: Option<String>,
    cache_control: Option<String>,
}

struct StubS3Server {
    endpoint: String,
    objects: Arc<Mutex<HashMap<String, StubObject>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StubS3Server {
    fn start() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind stub S3");
        let addr = server.server_addr().to_ip().expect("socket addr");
        let endpoint = format!("http://{addr}");
        let objects: Arc<Mutex<HashMap<String, StubObject>>> = Arc::new(Mutex::new(HashMap::new()));
        let objects_bg = objects.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let req = match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(r)) => r,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                Self::handle_request(req, &objects_bg);
            }
        });

        Self {
            endpoint,
            objects,
            stop,
            handle: Some(handle),
        }
    }

    fn handle_request(
        mut req: tiny_http::Request,
        objects: &Arc<Mutex<HashMap<String, StubObject>>>,
    ) {
        let has_sigv4 = req.headers().iter().any(|h| {
            h.field.equiv("Authorization") && h.value.as_str().starts_with("AWS4-HMAC-SHA256 ")
        });
        if !has_sigv4 {
            let _ = req
                .respond(tiny_http::Response::from_string("missing sigv4").with_status_code(403));
            return;
        }

        let path = req.url().trim_start_matches('/').to_string();
        let header_val = |name: &'static str| -> Option<String> {
            req.headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str().to_string())
        };

        match req.method() {
            tiny_http::Method::Get => {
                let guard = objects.lock().unwrap();
                match guard.get(&path) {
                    Some(obj) => {
                        let mut resp =
                            tiny_http::Response::from_data(obj.bytes.clone()).with_status_code(200);
                        resp.add_header(
                            tiny_http::Header::from_bytes("ETag", obj.etag.as_bytes()).unwrap(),
                        );
                        let _ = req.respond(resp);
                    }
                    None => {
                        let _ = req.respond(
                            tiny_http::Response::from_string("NoSuchKey").with_status_code(404),
                        );
                    }
                }
            }
            tiny_http::Method::Put => {
                let if_match = header_val("If-Match");
                let if_none_match = header_val("If-None-Match");
                let content_type = header_val("Content-Type");
                let cache_control = header_val("Cache-Control");
                let mut body = Vec::new();
                req.as_reader().read_to_end(&mut body).unwrap();

                let mut guard = objects.lock().unwrap();
                if if_none_match.as_deref() == Some("*") && guard.contains_key(&path) {
                    let _ = req.respond(
                        tiny_http::Response::from_string("PreconditionFailed")
                            .with_status_code(412),
                    );
                    return;
                }
                if let Some(expected) = if_match {
                    let norm_exp = expected.trim().trim_matches('"');
                    let matches = guard
                        .get(&path)
                        .is_some_and(|o| o.etag.trim_matches('"') == norm_exp);
                    if !matches {
                        let _ = req.respond(
                            tiny_http::Response::from_string("PreconditionFailed")
                                .with_status_code(412),
                        );
                        return;
                    }
                }

                let etag = format!("\"{}\"", HEXLOWER.encode(blake3::hash(&body).as_bytes()));
                guard.insert(
                    path,
                    StubObject {
                        bytes: body,
                        etag: etag.clone(),
                        content_type,
                        cache_control,
                    },
                );
                let mut resp = tiny_http::Response::empty(200);
                resp.add_header(tiny_http::Header::from_bytes("ETag", etag.as_bytes()).unwrap());
                let _ = req.respond(resp);
            }
            tiny_http::Method::Delete => {
                let mut guard = objects.lock().unwrap();
                guard.remove(&path);
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            _ => {
                let _ = req.respond(tiny_http::Response::empty(405));
            }
        }
    }
}

impl Drop for StubS3Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test]
async fn s3_storage_loopback_integration_suite() {
    let stub = StubS3Server::start();
    let cfg = S3Config {
        endpoint: stub.endpoint.clone(),
        bucket: "riftpipe-priv".to_string(),
        region: "us-east-1".to_string(),
        access_key_id: "testkey".to_string(),
        secret_access_key: "testsecret".to_string(),
        path_style: true,
        head_bucket: Some("riftpipe-heads".to_string()),
        prefix: Some("integ".to_string()),
    };
    let s3: Arc<dyn Storage> = Arc::new(S3Storage::new(cfg).expect("S3Storage"));
    run_full_storage_suite(s3, "S3Storage(loopback)").await;

    // Verify HEAD_S3_BUCKET routing and public head cache headers.
    let guard = stub.objects.lock().unwrap();
    let head_entries: Vec<_> = guard
        .iter()
        .filter(|(k, _)| k.starts_with("riftpipe-heads/integ/heads/"))
        .collect();
    assert!(
        !head_entries.is_empty(),
        "heads/* objects must be routed to HEAD_S3_BUCKET"
    );
    for (k, obj) in head_entries {
        assert_eq!(obj.bytes.len(), head::HEAD_BLOB_LEN, "{k}: 161-byte head");
        assert_eq!(
            obj.content_type.as_deref(),
            Some("application/octet-stream"),
            "{k}: Content-Type"
        );
        assert_eq!(
            obj.cache_control.as_deref(),
            Some("no-store"),
            "{k}: Cache-Control"
        );
    }
}

struct MinioChild {
    child: Child,
    data_dir: PathBuf,
}

impl Drop for MinioChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn find_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn fmt_amz_date(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    let date = format!("{y:04}{m:02}{d:02}");
    let datetime = format!("{date}T{hour:02}{min:02}{sec:02}Z");
    (date, datetime)
}

async fn ensure_s3_bucket(
    client: &reqwest::Client,
    endpoint: &str,
    bucket: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
) -> Result<(), String> {
    let url = url::Url::parse(endpoint).map_err(|e| format!("bad endpoint {endpoint}: {e}"))?;
    let host = match url.port() {
        Some(p) => format!("{}:{p}", url.host_str().unwrap_or("127.0.0.1")),
        None => url.host_str().unwrap_or("127.0.0.1").to_string(),
    };
    let canonical_uri = format!("/{bucket}");
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (date_stamp, amz_date) = fmt_amz_date(unix_secs);
    let payload_hash = HEXLOWER.encode(&Sha256::digest(b""));

    let canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request =
        format!("PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        HEXLOWER.encode(&Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = HEXLOWER.encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={sig}"
    );

    let full_url = format!("{}{canonical_uri}", endpoint.trim_end_matches('/'));
    let resp = client
        .request(Method::PUT, &full_url)
        .header("host", &host)
        .header("x-amz-date", &amz_date)
        .header("x-amz-content-sha256", &payload_hash)
        .header("authorization", auth)
        .send()
        .await
        .map_err(|e| format!("create bucket {bucket} failed: {e}"))?;
    let status = resp.status();
    if status.is_success() || status.as_u16() == 409 {
        Ok(())
    } else {
        let body = resp.text().await.unwrap_or_default();
        Err(format!("create bucket {bucket} HTTP {status}: {body}"))
    }
}

#[tokio::test]
async fn minio_s3_storage_integration_suite() {
    let mut spawned: Option<MinioChild> = None;

    let (endpoint, access_key, secret_key, region, bucket, head_bucket) = if let Some(ep) =
        non_empty_env("MINIO_ENDPOINT").or_else(|| non_empty_env("S3_ENDPOINT"))
    {
        (
            ep,
            non_empty_env("MINIO_ACCESS_KEY")
                .or_else(|| non_empty_env("S3_ACCESS_KEY_ID"))
                .unwrap_or_else(|| "minioadmin".to_string()),
            non_empty_env("MINIO_SECRET_KEY")
                .or_else(|| non_empty_env("S3_SECRET_ACCESS_KEY"))
                .unwrap_or_else(|| "minioadmin".to_string()),
            non_empty_env("S3_REGION").unwrap_or_else(|| "us-east-1".to_string()),
            non_empty_env("S3_BUCKET").unwrap_or_else(|| "riftpipe-priv".to_string()),
            non_empty_env("HEAD_S3_BUCKET").or_else(|| Some("riftpipe-heads".to_string())),
        )
    } else {
        let port = find_free_port();
        let data_dir = temp_dir("minio-data");
        let addr = format!("127.0.0.1:{port}");
        match Command::new("minio")
            .arg("server")
            .arg(&data_dir)
            .arg("--address")
            .arg(&addr)
            .env("MINIO_ROOT_USER", "minioadmin")
            .env("MINIO_ROOT_PASSWORD", "minioadmin")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                spawned = Some(MinioChild { child, data_dir });
                (
                    format!("http://{addr}"),
                    "minioadmin".to_string(),
                    "minioadmin".to_string(),
                    "us-east-1".to_string(),
                    "riftpipe-priv".to_string(),
                    Some("riftpipe-heads".to_string()),
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_dir_all(&data_dir);
                eprintln!(
                        "skipping minio_s3_storage_integration_suite: neither MINIO_ENDPOINT/S3_ENDPOINT nor `minio` binary on PATH"
                    );
                return;
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&data_dir);
                panic!("failed to spawn minio: {e}");
            }
        }
    };

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    if spawned.is_some() {
        let health_url = format!("{}/minio/health/live", endpoint.trim_end_matches('/'));
        let mut ready = false;
        for _ in 0..40 {
            if let Ok(r) = http.get(&health_url).send().await {
                if r.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ready, "spawned minio did not become live at {health_url}");
    }

    ensure_s3_bucket(&http, &endpoint, &bucket, &region, &access_key, &secret_key)
        .await
        .expect("ensure private bucket");
    if let Some(hb) = &head_bucket {
        ensure_s3_bucket(&http, &endpoint, hb, &region, &access_key, &secret_key)
            .await
            .expect("ensure head bucket");
    }

    let unique_prefix = format!("integ-{}-{}", std::process::id(), rand::random::<u64>());
    let cfg = S3Config {
        endpoint,
        bucket,
        region,
        access_key_id: access_key,
        secret_access_key: secret_key,
        path_style: true,
        head_bucket,
        prefix: Some(unique_prefix),
    };
    let s3: Arc<dyn Storage> = Arc::new(S3Storage::new(cfg).expect("S3Storage"));
    run_full_storage_suite(s3, "MinIO(S3Storage)").await;
    drop(spawned);
}
