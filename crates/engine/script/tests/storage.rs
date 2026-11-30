//! Storage APIs (Web Storage, IndexedDB, Cache API) through an in-process
//! storage backend.

use std::rc::Rc;

use rustomium_script::{Page, PageOptions};
use rustomium_storage::{Config, LocalBackend, StorageBackend};

fn page(backend: Rc<dyn StorageBackend>, url: &str) -> Page {
    let mut p = Page::new(PageOptions {
        url: url.into(),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    rustomium_bindings::storage::set_backend(p.env(), Some(backend));
    p
}

fn run(backend: Rc<dyn StorageBackend>, script: &str) -> Vec<String> {
    let mut p = page(backend, "https://example.com/");
    p.load(&format!("<script>{script}</script>"), 10_000.0);
    p.take_console()
        .into_iter()
        .map(|m| format!("{}: {}", m.level, m.text))
        .collect()
}

fn memory() -> Rc<dyn StorageBackend> {
    Rc::new(LocalBackend::new(Config::new(None)))
}

#[test]
fn local_storage_basics() {
    let out = run(
        memory(),
        "localStorage.setItem('a', 1); localStorage.b = 'x'; console.log(localStorage.length, localStorage.getItem('a'), localStorage.b, Object.keys(localStorage).join());",
    );
    assert_eq!(out, ["log: 2 1 x a,b"]);
}

#[test]
fn local_storage_persists_across_pages_of_a_profile() {
    let dir = std::env::temp_dir().join(format!("rustomium-script-storage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let b: Rc<dyn StorageBackend> = Rc::new(LocalBackend::new(Config::new(Some(dir.clone()))));
        run(b, "localStorage.setItem('kept', 'yes')");
    }
    let b: Rc<dyn StorageBackend> = Rc::new(LocalBackend::new(Config::new(Some(dir.clone()))));
    let out = run(b, "console.log(localStorage.getItem('kept'))");
    assert_eq!(out, ["log: yes"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn indexeddb_round_trip() {
    let out = run(
        memory(),
        r#"
        const req = indexedDB.open('db', 1);
        req.onupgradeneeded = () => {
          const db = req.result;
          const s = db.createObjectStore('s', { keyPath: 'id', autoIncrement: true });
          s.createIndex('by_tag', 'tag');
          s.add({ tag: 'b', when: new Date(5), m: new Map([[1, 2]]) });
          s.add({ tag: 'a', bytes: new Uint8Array([1, 2, 3]) });
        };
        req.onerror = () => console.log('open error', req.error && req.error.name);
        req.onsuccess = () => {
          const db = req.result;
          const t = db.transaction('s');
          const s = t.objectStore('s');
          s.get(1).onsuccess = (e) => console.log('get', JSON.stringify(e.target.result.id), e.target.result.when.getTime(), e.target.result.m.get(1));
          s.index('by_tag').getAll().onsuccess = (e) => console.log('index', e.target.result.map((v) => v.id).join());
          const c = s.openCursor(null, 'prev');
          c.onsuccess = () => {
            const cur = c.result;
            if (cur) { console.log('cursor', cur.key); cur.continue(); }
          };
          t.oncomplete = () => console.log('complete');
        };
        "#,
    );
    assert_eq!(
        out,
        [
            "log: get 1 5 2",
            "log: index 2,1",
            "log: cursor 2",
            "log: cursor 1",
            "log: complete"
        ],
        "{out:?}"
    );
}

/// The Chromium branch of detectIncognito (as bundled by tlh.js on Gedi
/// sites and by cnn.com): `navigator.vendor`, `eval.toString()`, then the
/// prefixed quota API, private when the quota is under twice the JS heap
/// limit (1 GiB without `performance.memory`).
const DETECT_INCOGNITO: &str = r#"
  new Promise((resolve, reject) => {
    const v = navigator.vendor;
    if (v === undefined || v.indexOf('Google') !== 0 || eval.toString().length !== 33) {
      return reject(new Error('detectIncognito cannot determine the browser'));
    }
    navigator.webkitTemporaryStorage.queryUsageAndQuota((usage, quota) => {
      const limit = window.performance && performance.memory ? performance.memory.jsHeapSizeLimit : 1073741824;
      resolve({ isPrivate: Math.round(quota / 1048576) < 2 * Math.round(limit / 1048576), usage });
    }, (e) => reject(new Error('detectIncognito somehow failed to query storage quota: ' + e.message)));
  }).then((r) => console.log('private', r.isPrivate, r.usage), (e) => console.log('error', e.message));
"#;

#[test]
fn chrome_quota_api_answers_like_estimate() {
    let out = run(
        memory(),
        r#"
        const q = navigator.webkitTemporaryStorage;
        console.log(q === navigator.webkitPersistentStorage, String(q), typeof DeprecatedStorageQuota,
          Object.getOwnPropertyNames(Object.getPrototypeOf(q)).sort().join());
        try { q.queryUsageAndQuota(); } catch (e) { console.log(e.name); }
        navigator.storage.estimate().then((e) => {
          q.queryUsageAndQuota((usage, quota) => console.log('query', usage === e.usage, quota === e.quota));
          q.requestQuota(1024, (granted) => console.log('granted', granted));
        });
        "#,
    );
    assert_eq!(
        out,
        [
            "log: true [object DeprecatedStorageQuota] undefined constructor,queryUsageAndQuota,requestQuota",
            "log: TypeError",
            "log: query true true",
            "log: granted 1024",
        ],
        "{out:?}"
    );
}

#[test]
fn detect_incognito_identifies_chrome() {
    // In memory (a private window): private.
    assert_eq!(run(memory(), DETECT_INCOGNITO), ["log: private true 0"]);
    // A profile on disk: not private.
    let dir =
        std::env::temp_dir().join(format!("rustomium-script-incognito-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let b: Rc<dyn StorageBackend> = Rc::new(LocalBackend::new(Config::new(Some(dir.clone()))));
    assert_eq!(run(b, DETECT_INCOGNITO), ["log: private false 0"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn indexeddb_stores_crypto_keys() {
    // Non-extractable keys survive storage (the usual way pages keep them).
    let out = run(
        memory(),
        r#"
        (async () => {
          const s = crypto.subtle;
          const pair = await s.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, false, ['sign', 'verify']);
          const aes = await s.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
          const db = await new Promise((resolve, reject) => {
            const req = indexedDB.open('keys', 1);
            req.onupgradeneeded = () => req.result.createObjectStore('k');
            req.onsuccess = () => resolve(req.result);
            req.onerror = () => reject(req.error);
          });
          await new Promise((resolve) => {
            const t = db.transaction('k', 'readwrite');
            t.objectStore('k').put({ pair, aes }, 1);
            t.oncomplete = resolve;
          });
          const got = await new Promise((resolve) => {
            db.transaction('k').objectStore('k').get(1).onsuccess = (e) => resolve(e.target.result);
          });
          const k = got.pair.privateKey;
          console.log(k instanceof CryptoKey, k.type, k.extractable, k.algorithm.namedCurve, k.usages.join(','));
          const data = new Uint8Array([1, 2, 3]);
          const sig = await s.sign({ name: 'ECDSA', hash: 'SHA-256' }, k, data);
          console.log(await s.verify({ name: 'ECDSA', hash: 'SHA-256' }, pair.publicKey, sig, data));
          const iv = new Uint8Array(12);
          const ct = await s.encrypt({ name: 'AES-GCM', iv }, aes, data);
          const pt = await s.decrypt({ name: 'AES-GCM', iv }, got.aes, ct);
          console.log(got.aes.algorithm.length, Array.from(new Uint8Array(pt)).join());
          await s.exportKey('raw', got.aes).catch((e) => console.log(e.name));
        })().catch((e) => console.log('FAILED', e.name, e.message));
        "#,
    );
    assert_eq!(
        out,
        [
            "log: true private false P-256 sign",
            "log: true",
            "log: 256 1,2,3",
            "log: InvalidAccessError",
        ],
        "{out:?}"
    );
}
