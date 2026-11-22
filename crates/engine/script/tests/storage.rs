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
