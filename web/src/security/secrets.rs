//! This browser's secrets — the device signing seed, the iroh endpoint key and the hosted board
//! secret — sealed at rest: IndexedDB `riftpipe-secrets` holds each value AES-GCM encrypted under
//! a **non-extractable** WebCrypto key (`keys/master`), so neither page script nor a copy of the
//! profile's storage files can read the key bytes. The plaintext lives only in this tab's memory
//! (the cache below), which keeps the callers synchronous.
//!
//! Migration from localStorage never loses a value: the sealed copy is written, read back and
//! compared before the plaintext is removed. Nothing here ever overwrites or deletes a sealed
//! record it can't read: a store whose master key is missing (or whose records won't open) fails
//! the unlock, and the tab falls back to localStorage for that session, leaving IndexedDB as it
//! was. Errors name the key, never a value.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(inline_js = r#"
const DB_NAME = "riftpipe-secrets";
let dbP = null;
let keyP = null;
// Writes and reads run in call order: a read (getAll/getOne) waits for every write queued
// before it, so an unlock right after a set sees that set.
let queue = Promise.resolve();
let channel = null;

function enqueue(job) {
  const p = queue.then(job);
  queue = p.catch(() => {});
  return p;
}
function req(r) {
  return new Promise((resolve, reject) => {
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error);
  });
}
function txDone(tx) {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onabort = () => reject(tx.error || new Error("IndexedDB transaction aborted"));
  });
}
function aad(k) {
  // The record's key is authenticated with it: a sealed value can't be moved to another key.
  return new TextEncoder().encode("riftpipe-secrets:" + k);
}
function openStore() {
  if (dbP) return dbP;
  dbP = new Promise((resolve, reject) => {
    const r = indexedDB.open(DB_NAME, 1);
    r.onupgradeneeded = () => {
      const db = r.result;
      if (!db.objectStoreNames.contains("keys")) db.createObjectStore("keys");
      if (!db.objectStoreNames.contains("vals")) db.createObjectStore("vals");
    };
    r.onsuccess = () => {
      const db = r.result;
      db.onversionchange = () => { db.close(); dbP = null; keyP = null; };
      resolve(db);
    };
    r.onerror = () => reject(r.error);
  });
  dbP.catch(() => { dbP = null; });
  return dbP;
}
async function loadOrMintMaster() {
  const db = await openStore();
  const tx = db.transaction(["keys", "vals"], "readonly");
  const [have, sealed] = await Promise.all([
    req(tx.objectStore("keys").get("master")),
    req(tx.objectStore("vals").count()),
  ]);
  if (have) return have;
  // Never mint over sealed values: a new key couldn't open them, and the next write would
  // replace one with a value sealed under the new key.
  if (sealed > 0) throw new Error("the sealed store has values but no master key; not minting a new one");
  const fresh = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false /* non-extractable */, ["encrypt", "decrypt"]);
  try {
    const add = db.transaction("keys", "readwrite");
    add.objectStore("keys").add(fresh, "master");
    await txDone(add);
    return fresh;
  } catch (e) {
    if (!e || e.name !== "ConstraintError") throw e;
    // Another tab added its key first: use that one.
    const won = await req(db.transaction("keys", "readonly").objectStore("keys").get("master"));
    if (!won) throw new Error("master key vanished after a concurrent add");
    return won;
  }
}
function masterKey() {
  if (!keyP) {
    keyP = loadOrMintMaster();
    keyP.catch(() => { keyP = null; });
  }
  return keyP;
}
async function openRecord(key, k, rec) {
  if (!rec || !(rec.iv instanceof Uint8Array) || !(rec.ct instanceof ArrayBuffer)) throw new Error("malformed sealed record " + k);
  const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: rec.iv, additionalData: aad(k) }, key, rec.ct);
  return new TextDecoder("utf-8", { fatal: true }).decode(plain);
}

export function sealedStoreAvailable() {
  return typeof indexedDB !== "undefined" && indexedDB !== null
    && typeof crypto !== "undefined" && !!crypto.subtle;
}
export function sealPut(k, text) {
  return enqueue(async () => {
    const key = await masterKey();
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: aad(k) }, key, new TextEncoder().encode(text));
    const db = await openStore();
    const tx = db.transaction("vals", "readwrite");
    tx.objectStore("vals").put({ iv, ct }, k);
    await txDone(tx);
  });
}
export function sealDel(k) {
  return enqueue(async () => {
    const db = await openStore();
    const tx = db.transaction("vals", "readwrite");
    tx.objectStore("vals").delete(k);
    await txDone(tx);
  });
}
/** Every sealed value as [[key, text], …]; rejects if any record won't open. */
export function sealGetAll() {
  return enqueue(async () => {
    const key = await masterKey();
    const db = await openStore();
    const tx = db.transaction("vals", "readonly");
    const store = tx.objectStore("vals");
    const [ks, recs] = await Promise.all([req(store.getAllKeys()), req(store.getAll())]);
    const out = [];
    for (let i = 0; i < ks.length; i++) out.push([String(ks[i]), await openRecord(key, ks[i], recs[i])]);
    return out;
  });
}
/** One sealed value, or undefined when there is none. */
export function sealGet(k) {
  return enqueue(async () => {
    const key = await masterKey();
    const db = await openStore();
    const rec = await req(db.transaction("vals", "readonly").objectStore("vals").get(k));
    return rec === undefined ? undefined : await openRecord(key, k, rec);
  });
}
/** Call `onKey(k)` when another tab changed sealed value `k` (installed once). */
export function sealListen(onKey) {
  if (channel || typeof BroadcastChannel === "undefined") return;
  channel = new BroadcastChannel("riftpipe:secrets");
  channel.onmessage = (e) => {
    const k = e.data && e.data.key;
    if (typeof k === "string") onKey(k);
  };
}
/** Tell the other tabs sealed value `k` changed — the key's name only, never its value. */
export function sealAnnounce(k) {
  if (!channel) return;
  try { channel.postMessage({ key: k }); } catch (_) { /* channel closed */ }
}
"#)]
extern "C" {
    #[wasm_bindgen(js_name = sealedStoreAvailable)]
    fn sealed_store_available() -> bool;
    #[wasm_bindgen(js_name = sealPut)]
    fn seal_put(k: &str, text: &str) -> js_sys::Promise;
    #[wasm_bindgen(js_name = sealDel)]
    fn seal_del(k: &str) -> js_sys::Promise;
    #[wasm_bindgen(js_name = sealGetAll)]
    fn seal_get_all() -> js_sys::Promise;
    #[wasm_bindgen(js_name = sealGet)]
    fn seal_get(k: &str) -> js_sys::Promise;
    #[wasm_bindgen(js_name = sealListen)]
    fn seal_listen(on_key: &Closure<dyn FnMut(String)>);
    #[wasm_bindgen(js_name = sealAnnounce)]
    fn seal_announce(k: &str);
}

/// The localStorage keys whose values are secret and move into the sealed store.
pub(crate) const SECRET_KEYS: [&str; 3] = ["riftpipe:device", "riftpipe:iroh_sk", "riftpipe:board_secret"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// `unlock` hasn't finished: reads and writes go to localStorage (with a console.error).
    Locked,
    /// The cache holds the sealed values; writes are sealed.
    Sealed,
    /// No IndexedDB / WebCrypto, or the sealed store failed to open: localStorage, as before.
    Plain,
}

thread_local! {
    static MODE: Cell<Mode> = const { Cell::new(Mode::Locked) };
    static CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static WARNED_LOCKED: Cell<bool> = const { Cell::new(false) };
    static LISTENING: Cell<bool> = const { Cell::new(false) };
}

fn mode() -> Mode {
    MODE.with(|m| m.get())
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

fn warn_locked(key: &str) {
    if !WARNED_LOCKED.with(|w| w.replace(true)) {
        web_sys::console::error_1(
            &format!("[secrets] {key} used before unlockSecrets() finished; using localStorage").into(),
        );
    }
}

/// `"<what>: <the JS error>"` for the console — JS errors here never carry a secret value.
fn describe(what: &str, e: &JsValue) -> String {
    let msg = e
        .dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.message()))
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"));
    format!("{what}: {msg}")
}

/// Open the sealed store, fill the cache from it, then migrate: each [`SECRET_KEYS`] entry still in
/// localStorage and not sealed is sealed, read back and compared, and only then removed from
/// localStorage. Without IndexedDB or `crypto.subtle` (or if the store won't open) this tab keeps
/// using localStorage, and says so in the console. Calling it again re-reads the store.
#[wasm_bindgen(js_name = unlockSecrets)]
pub async fn unlock() {
    if !sealed_store_available() {
        if mode() != Mode::Plain {
            web_sys::console::warn_1(
                &"[secrets] no IndexedDB or WebCrypto here: the device key, iroh key and board secret stay in localStorage (plaintext)".into(),
            );
        }
        MODE.with(|m| m.set(Mode::Plain));
        return;
    }
    match load_and_migrate().await {
        Ok(()) => {
            MODE.with(|m| m.set(Mode::Sealed));
            listen();
        }
        Err(e) => {
            web_sys::console::error_1(
                &format!("[secrets] the sealed store didn't open ({e}); this tab uses localStorage and leaves the store untouched").into(),
            );
            MODE.with(|m| m.set(Mode::Plain));
        }
    }
}

async fn load_and_migrate() -> Result<(), String> {
    let all = JsFuture::from(seal_get_all()).await.map_err(|e| describe("reading the sealed values", &e))?;
    let mut cache = HashMap::new();
    for pair in js_sys::Array::from(&all).iter() {
        let pair = js_sys::Array::from(&pair);
        if let (Some(k), Some(v)) = (pair.get(0).as_string(), pair.get(1).as_string()) {
            cache.insert(k, v);
        }
    }
    let store = local_storage();
    for key in SECRET_KEYS {
        let Some(plain) = store.as_ref().and_then(|s| s.get_item(key).ok().flatten()) else { continue };
        match cache.get(key) {
            // A migration interrupted after the sealed copy was written: drop the plaintext.
            Some(sealed) if *sealed == plain => {
                let _ = store.as_ref().map(|s| s.remove_item(key));
            }
            Some(_) => web_sys::console::warn_1(
                &format!("[secrets] {key}: localStorage holds a different value than the sealed store; using the sealed one and leaving localStorage as it is").into(),
            ),
            None => match migrate_one(key, &plain).await {
                Ok(()) => {
                    cache.insert(key.to_string(), plain);
                    let _ = store.as_ref().map(|s| s.remove_item(key));
                }
                Err(e) => web_sys::console::error_1(
                    &format!("[secrets] {key} couldn't be sealed ({e}); it stays in localStorage").into(),
                ),
            },
        }
    }
    CACHE.with(|c| *c.borrow_mut() = cache);
    Ok(())
}

/// Seal `plain` under `key`, then read it back and compare.
async fn migrate_one(key: &str, plain: &str) -> Result<(), String> {
    JsFuture::from(seal_put(key, plain)).await.map_err(|e| describe("write", &e))?;
    let back = JsFuture::from(seal_get(key)).await.map_err(|e| describe("read-back", &e))?;
    if back.as_string().as_deref() == Some(plain) {
        Ok(())
    } else {
        Err("the read-back differs".into())
    }
}

/// Another tab changed `key`: re-read it into the cache.
fn listen() {
    if LISTENING.with(|l| l.replace(true)) {
        return;
    }
    let on_key = Closure::<dyn FnMut(String)>::new(|key: String| {
        wasm_bindgen_futures::spawn_local(async move {
            match JsFuture::from(seal_get(&key)).await {
                Ok(v) => CACHE.with(|c| match v.as_string() {
                    Some(text) => {
                        c.borrow_mut().insert(key, text);
                    }
                    None => {
                        c.borrow_mut().remove(&key);
                    }
                }),
                Err(e) => web_sys::console::error_1(&describe(&format!("[secrets] re-reading {key}"), &e).into()),
            }
        });
    });
    seal_listen(&on_key);
    on_key.forget(); // lives as long as the page
}

/// The value of secret `key`: the sealed one, else (not unlocked, no sealed store, or a value that
/// couldn't be migrated) localStorage's.
pub(crate) fn get(key: &str) -> Option<String> {
    match mode() {
        Mode::Sealed => {
            if let Some(v) = CACHE.with(|c| c.borrow().get(key).cloned()) {
                return Some(v);
            }
        }
        Mode::Locked => warn_locked(key),
        Mode::Plain => {}
    }
    local_storage()?.get_item(key).ok().flatten()
}

fn set_plain(key: &str, val: &str) -> Result<(), JsValue> {
    if mode() == Mode::Locked {
        warn_locked(key);
    }
    local_storage()
        .ok_or_else(|| JsValue::from_str("localStorage unavailable"))?
        .set_item(key, val)
}

/// Update the cache immediately and enqueue the seal. The future finishes the write and notifies
/// other tabs once it commits. Without a sealed store, the localStorage write is synchronous.
fn cache_and_queue_set(
    key: &str,
    val: &str,
) -> Option<impl std::future::Future<Output = ()> + 'static> {
    if mode() != Mode::Sealed {
        let _ = set_plain(key, val);
        return None;
    }
    CACHE.with(|c| c.borrow_mut().insert(key.to_string(), val.to_string()));
    // Queued now (not inside the spawned task), so a later read is ordered after this write.
    let put = JsFuture::from(seal_put(key, val));
    let key = key.to_string();
    Some(async move {
        match put.await {
            Ok(_) => seal_announce(&key),
            Err(e) => {
                web_sys::console::error_1(&describe(&format!("[secrets] sealing {key}"), &e).into())
            }
        }
    })
}

pub(crate) fn set(key: &str, val: &str) {
    if let Some(write) = cache_and_queue_set(key, val) {
        wasm_bindgen_futures::spawn_local(write);
    }
}

/// Remove secret `key` from the cache, the sealed store and localStorage.
pub(crate) fn remove(key: &str) {
    if let Some(s) = local_storage() {
        let _ = s.remove_item(key);
    }
    if mode() != Mode::Sealed {
        if mode() == Mode::Locked {
            warn_locked(key);
        }
        return;
    }
    CACHE.with(|c| c.borrow_mut().remove(key));
    let del = JsFuture::from(seal_del(key));
    let key = key.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        match del.await {
            Ok(_) => seal_announce(&key),
            Err(e) => web_sys::console::error_1(&describe(&format!("[secrets] removing {key}"), &e).into()),
        }
    });
}

/// JS: the value of secret `key` (see [`get`]); call after `unlockSecrets()`.
#[wasm_bindgen(js_name = secretGet)]
pub fn secret_get(key: String) -> Option<String> {
    get(&key)
}

/// JS: update a secret's cache now and resolve after its write attempt. Call after
/// `unlockSecrets()`. A failed seal is logged and leaves the cached value usable in this tab.
#[wasm_bindgen(js_name = secretSet)]
pub fn secret_set(key: String, val: String) -> js_sys::Promise {
    let Some(write) = cache_and_queue_set(&key, &val) else {
        return js_sys::Promise::resolve(&JsValue::UNDEFINED);
    };
    wasm_bindgen_futures::future_to_promise(async move {
        write.await;
        Ok(JsValue::UNDEFINED)
    })
}

/// JS: store a secret, resolving only after it can be read by a new document. Call after
/// `unlockSecrets()`; unlike [`secret_set`], a failed write leaves the cached value unchanged.
#[wasm_bindgen(js_name = secretSetPersisted)]
pub async fn secret_set_persisted(key: String, val: String) -> Result<(), JsValue> {
    if mode() != Mode::Sealed {
        return set_plain(&key, &val);
    }
    JsFuture::from(seal_put(&key, &val)).await?;
    seal_announce(&key);
    CACHE.with(|c| c.borrow_mut().insert(key, val));
    Ok(())
}

/// JS: remove secret `key` (see [`remove`]); call after `unlockSecrets()`.
#[wasm_bindgen(js_name = secretRemove)]
pub fn secret_remove(key: String) {
    remove(&key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    #[wasm_bindgen(inline_js = r#"
export function masterKeyRecord() {
  return new Promise((resolve, reject) => {
    const r = indexedDB.open("riftpipe-secrets", 1);
    r.onsuccess = () => {
      const g = r.result.transaction("keys", "readonly").objectStore("keys").get("master");
      g.onsuccess = () => { r.result.close(); resolve(g.result); };
      g.onerror = () => reject(g.error);
    };
    r.onerror = () => reject(r.error);
  });
}
export function exportRejects(key) {
  return crypto.subtle.exportKey("raw", key).then(() => false, () => true);
}
"#)]
    extern "C" {
        #[wasm_bindgen(js_name = masterKeyRecord)]
        fn master_key_record() -> js_sys::Promise;
        #[wasm_bindgen(js_name = exportRejects)]
        fn export_rejects(key: &JsValue) -> js_sys::Promise;
    }

    fn ls() -> web_sys::Storage {
        local_storage().expect("localStorage")
    }

    async fn sealed(key: &str) -> Option<String> {
        JsFuture::from(seal_get(key)).await.expect("sealed read").as_string()
    }

    /// A value set after unlock is in the sealed store: a fresh unlock (a reload's cache) returns
    /// it, and nothing of it is in localStorage.
    #[wasm_bindgen_test]
    async fn secrets_set_survives_a_cache_reload() {
        unlock().await;
        assert_eq!(mode(), Mode::Sealed);
        let v = "ab".repeat(32);
        set("riftpipe:board_secret", &v);
        CACHE.with(|c| c.borrow_mut().clear());
        unlock().await;
        assert_eq!(get("riftpipe:board_secret").as_deref(), Some(v.as_str()));
        assert_eq!(ls().get_item("riftpipe:board_secret").unwrap(), None, "never written as plaintext");
        assert_eq!(sealed("riftpipe:board_secret").await.as_deref(), Some(v.as_str()));

        remove("riftpipe:board_secret");
        unlock().await;
        assert_eq!(get("riftpipe:board_secret"), None, "removed from the sealed store too");
    }

    /// A plaintext `riftpipe:device` in localStorage moves into IndexedDB and leaves localStorage;
    /// an equal leftover plaintext copy is dropped, a different one is left alone.
    #[wasm_bindgen_test]
    async fn secrets_migrate_plaintext_out_of_local_storage() {
        unlock().await;
        remove("riftpipe:device");
        let seed = "cd".repeat(32);
        ls().set_item("riftpipe:device", &seed).unwrap();
        unlock().await;
        assert_eq!(ls().get_item("riftpipe:device").unwrap(), None, "plaintext removed");
        assert_eq!(sealed("riftpipe:device").await.as_deref(), Some(seed.as_str()), "sealed copy");
        assert_eq!(get("riftpipe:device").as_deref(), Some(seed.as_str()));
        assert_eq!(crate::sync::tree_sync::device_id().len(), 64, "the device loads from the sealed seed");

        ls().set_item("riftpipe:device", &seed).unwrap();
        unlock().await;
        assert_eq!(ls().get_item("riftpipe:device").unwrap(), None, "an equal leftover is dropped");

        let other = "ef".repeat(32);
        ls().set_item("riftpipe:device", &other).unwrap();
        unlock().await;
        assert_eq!(get("riftpipe:device").as_deref(), Some(seed.as_str()), "the sealed value wins");
        assert_eq!(ls().get_item("riftpipe:device").unwrap().as_deref(), Some(other.as_str()), "never deleted");
        ls().remove_item("riftpipe:device").unwrap();
    }

    /// The master key is a non-extractable AES-GCM key: its raw bytes can't be exported.
    #[wasm_bindgen_test]
    async fn secrets_master_key_is_not_extractable() {
        unlock().await;
        let key = JsFuture::from(master_key_record()).await.expect("keys/master");
        assert!(!key.is_undefined(), "a master key exists after unlock");
        let extractable = js_sys::Reflect::get(&key, &"extractable".into()).unwrap();
        assert_eq!(extractable.as_bool(), Some(false));
        let alg = js_sys::Reflect::get(&key, &"algorithm".into()).unwrap();
        assert_eq!(js_sys::Reflect::get(&alg, &"name".into()).unwrap().as_string().as_deref(), Some("AES-GCM"));
        assert_eq!(JsFuture::from(export_rejects(&key)).await.unwrap().as_bool(), Some(true));
    }
}
