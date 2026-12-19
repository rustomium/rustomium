//! The File System Standard (origin private file system) through an
//! in-process storage backend on a temporary profile.

use std::rc::Rc;

use rustomium_script::{Page, PageOptions};
use rustomium_storage::{Config, LocalBackend, StorageBackend};

struct Profile(std::path::PathBuf);

impl Profile {
    fn new(name: &str) -> Profile {
        let dir =
            std::env::temp_dir().join(format!("rustomium-script-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Profile(dir)
    }

    fn backend(&self) -> Rc<dyn StorageBackend> {
        Rc::new(LocalBackend::new(Config::new(Some(self.0.clone()))))
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_at(backend: Rc<dyn StorageBackend>, url: &str, script: &str) -> Vec<String> {
    let mut p = Page::new(PageOptions {
        url: url.into(),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    rustomium_bindings::storage::set_backend(p.env(), Some(backend));
    p.load(
        &format!("<script>(async () => {{ {script} }})().catch((e) => console.log('error', e.name, e.message));</script>"),
        10_000.0,
    );
    p.take_console()
        .into_iter()
        .map(|m| format!("{}: {}", m.level, m.text))
        .collect()
}

fn run(backend: Rc<dyn StorageBackend>, script: &str) -> Vec<String> {
    run_at(backend, "https://example.com/", script)
}

#[test]
fn opfs_files_directories_and_writables() {
    let profile = Profile::new("basics");
    let out = run(
        profile.backend(),
        r#"
        const root = await navigator.storage.getDirectory();
        console.log(root.kind, JSON.stringify(root.name), String(root));
        const dir = await root.getDirectoryHandle('docs', { create: true });
        const file = await dir.getFileHandle('a.txt', { create: true });
        const w = await file.createWritable();
        await w.write('hello ');
        await w.write(new Uint8Array([119, 111, 114, 108, 100]));
        await w.write({ type: 'seek', position: 0 });
        await w.write('J');
        console.log('before close', (await file.getFile()).size);
        await w.close();
        const f = await file.getFile();
        console.log(f.name, f.size, await f.text());
        const names = [];
        for await (const [n, h] of root) names.push(n + ':' + h.kind);
        console.log(names.join());
        console.log(JSON.stringify(await root.resolve(file)));
        console.log(await file.isSameEntry(await dir.getFileHandle('a.txt')));
        await file.move(root, 'b.txt');
        console.log(file.name, JSON.stringify(await root.resolve(file)));
        await root.removeEntry('docs');
        const e = await navigator.storage.estimate();
        console.log('usage', e.usage >= 11);
        try { await root.getFileHandle('../x'); } catch (err) { console.log(err.name); }
        "#,
    );
    assert_eq!(
        out,
        [
            "log: directory \"\" [object FileSystemDirectoryHandle]",
            "log: before close 0",
            "log: a.txt 11 Jello world",
            "log: docs:directory",
            "log: [\"docs\",\"a.txt\"]",
            "log: true",
            "log: b.txt [\"b.txt\"]",
            "log: usage true",
            "log: TypeError",
        ]
    );
}

#[test]
fn handles_clone_into_indexeddb() {
    let profile = Profile::new("idb");
    let out = run(
        profile.backend(),
        r#"
        const root = await navigator.storage.getDirectory();
        const file = await root.getFileHandle('k.txt', { create: true });
        const db = await new Promise((resolve, reject) => {
          const r = indexedDB.open('fs', 1);
          r.onupgradeneeded = () => r.result.createObjectStore('s');
          r.onsuccess = () => resolve(r.result);
          r.onerror = () => reject(r.error);
        });
        const tx = db.transaction('s', 'readwrite');
        const put = tx.objectStore('s').put([file, root], 'k');
        put.onerror = () => console.log('put error', put.error && put.error.name, put.error && put.error.message);
        const got = await new Promise((resolve, reject) => {
          const g = tx.objectStore('s').get('k');
          g.onsuccess = () => resolve(g.result);
          g.onerror = () => reject(g.error);
        });
        console.log(got[0].name, got[0].kind, await got[0].isSameEntry(file), await got[1].isSameEntry(root));
        "#,
    );
    assert_eq!(out, ["log: k.txt file true true"]);
}

#[test]
fn locks_follow_the_order_of_calls() {
    let profile = Profile::new("locks");
    let out = run(
        profile.backend(),
        r#"
        const root = await navigator.storage.getDirectory();
        const f = await root.getFileHandle('l.txt', { create: true });
        const a = await f.createWritable();
        const b = await f.createWritable();
        console.log(a.mode, await f.createWritable({ mode: 'exclusive' }).then(() => 'opened', (e) => e.name));
        await a.close();
        console.log(await f.move('m.txt').then(() => 'moved', (e) => e.name));
        await b.close();
        console.log(await f.move('m.txt').then(() => 'moved', (e) => e.name), f.name);
        // A move in progress holds the entry.
        const moving = f.move('n.txt');
        console.log(await f.createWritable().then(() => 'opened', (e) => e.name));
        await moving;
        const w = await f.createWritable();
        await w.close();
        console.log('done', f.name);
        "#,
    );
    assert_eq!(
        out,
        [
            "log: siloed NoModificationAllowedError",
            "log: NoModificationAllowedError",
            "log: moved m.txt",
            "log: NoModificationAllowedError",
            "log: done n.txt",
        ]
    );
}

#[test]
fn private_profiles_have_no_origin_private_file_system() {
    let backend: Rc<dyn StorageBackend> = Rc::new(LocalBackend::new(Config::new(None)));
    let out = run(
        backend,
        "await navigator.storage.getDirectory().then(() => console.log('ok'), (e) => console.log(e.name));",
    );
    assert_eq!(out, ["log: SecurityError"]);
}

#[test]
fn insecure_contexts_have_no_origin_private_file_system() {
    let profile = Profile::new("insecure");
    let out = run_at(
        profile.backend(),
        "http://example.com/",
        "await navigator.storage.getDirectory().then(() => console.log('ok'), (e) => console.log(e.name));",
    );
    assert_eq!(out, ["log: SecurityError"]);
}

// ------------------------------------------------------------ workers

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_bindings::workers::storage_router::StorageRouter;
use rustomium_bindings::workers::{ScriptRequest, ScriptResponse, WorkerEnvironment};
use rustomium_bindings::{NetRequest, NetResponse};
use rustomium_script::workers::MemoryEnvironment;

/// Worker scripts from memory; the page and its workers share one storage
/// connection (as in the renderer).
#[derive(Debug)]
struct Env {
    scripts: MemoryEnvironment,
    storage: Arc<StorageRouter>,
}

impl WorkerEnvironment for Env {
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        self.scripts.fetch_script(request)
    }

    fn net(&self, client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        self.scripts.net(client_url, request)
    }

    fn storage(&self) -> Option<Rc<dyn StorageBackend>> {
        let waker =
            rustomium_bindings::workers::current_thread_waker().unwrap_or_else(|| Arc::new(|| {}));
        Some(Rc::new(self.storage.consumer(waker)))
    }
}

/// Runs `page` (whose worker is `worker`) until it logs `DONE`.
fn run_with_worker(profile: &Profile, page_script: &str, worker: &str) -> Vec<String> {
    let backend: Arc<dyn StorageBackend + Send + Sync> =
        Arc::new(LocalBackend::new(Config::new(Some(profile.0.clone()))));
    let router = StorageRouter::new(backend);
    let scripts = MemoryEnvironment::new();
    scripts.insert(
        "https://example.com/w.js",
        "text/javascript",
        worker.as_bytes(),
    );
    let mut p = Page::new(PageOptions {
        url: "https://example.com/".into(),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(200_000_000));
    p.set_agent_wait_limit(Duration::from_secs(3));
    p.set_worker_environment(Some(Arc::new(Env {
        scripts,
        storage: router.clone(),
    })));
    let page_backend: Rc<dyn StorageBackend> = Rc::new(router.consumer(Arc::new(|| {})));
    rustomium_bindings::storage::set_backend(p.env(), Some(page_backend));
    p.load(
        &format!("<script>(async () => {{ {page_script} }})().catch((e) => {{ console.log('error', e.name, e.message); console.log('DONE'); }});</script>"),
        60_000.0,
    );
    let mut out: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for m in p.take_console() {
            out.push(m.text);
        }
        if out.iter().any(|l| l == "DONE") || Instant::now() > deadline {
            break;
        }
        p.agent().inbox.wait(Some(Duration::from_millis(20)));
        p.run_virtual(60_000.0);
    }
    out
}

#[test]
fn sync_access_handles_in_dedicated_workers() {
    let profile = Profile::new("sah");
    let out = run_with_worker(
        &profile,
        r#"
        const root = await navigator.storage.getDirectory();
        const file = await root.getFileHandle('s.bin', { create: true });
        const w = new Worker('w.js');
        w.onerror = (e) => { console.log('onerror', e.message); console.log('DONE'); };
        w.onmessage = async (e) => {
          console.log('worker', JSON.stringify(e.data));
          const f = await file.getFile();
          console.log('page', f.size, await f.text());
          console.log(typeof FileSystemSyncAccessHandle, typeof file.createSyncAccessHandle);
          console.log('DONE');
        };
        w.postMessage({ file });
        "#,
        r#"
        onmessage = async (e) => {
          try {
            const file = e.data.file;
            const h = await file.createSyncAccessHandle();
            const enc = new TextEncoder();
            const n = h.write(enc.encode('hello world'));
            h.write(enc.encode('J'), { at: 0 });
            const buf = new Uint8Array(5);
            const r = h.read(buf, { at: 6 });
            h.flush();
            const again = await file.createSyncAccessHandle().then(() => 'opened', (err) => err.name);
            const size = h.getSize();
            h.truncate(5);
            const size2 = h.getSize();
            h.close();
            let closed;
            try { h.getSize(); } catch (err) { closed = err.name; }
            postMessage([n, r, new TextDecoder().decode(buf), again, size, size2, closed, h.mode,
              typeof FileSystemSyncAccessHandle]);
          } catch (err) {
            postMessage(['error', err.name, err.message]);
          }
        };
        "#,
    );
    assert_eq!(
        out,
        [
            "worker [11,5,\"world\",\"NoModificationAllowedError\",11,5,\"InvalidStateError\",\"readwrite\",\"function\"]",
            "page 5 Jello",
            "undefined undefined",
            "DONE",
        ]
    );
}

#[test]
fn handles_post_to_workers_and_back() {
    let profile = Profile::new("post");
    let out = run_with_worker(
        &profile,
        r#"
        const root = await navigator.storage.getDirectory();
        const file = await root.getFileHandle('p.txt', { create: true });
        const w = new Worker('w.js');
        w.onerror = (e) => { console.log('onerror', e.message); console.log('DONE'); };
        w.onmessage = async (e) => {
          console.log('worker', JSON.stringify(e.data.info));
          if (!e.data.handles) return;
          console.log('back', e.data.handles[0].name, await e.data.handles[0].isSameEntry(file), e.data.handles[1].kind);
          console.log('DONE');
        };
        w.postMessage({ type: 'x', handles: [file, root] }, { targetOrigin: undefined });
        "#,
        r#"
        postMessage({ info: [typeof FileSystemHandle, typeof FileSystemSyncAccessHandle] });
        onmessage = async (e) => {
          try {
            const [f, d] = e.data.handles;
            const names = [];
            for await (const k of d.keys()) names.push(k);
            postMessage({ info: [f.name, f.kind, d.name, names], handles: e.data.handles }, { targetOrigin: undefined });
          } catch (err) {
            postMessage({ info: ['error', err.name, err.message] });
          }
        };
        "#,
    );
    assert_eq!(
        out,
        [
            "worker [\"function\",\"function\"]",
            "worker [\"p.txt\",\"file\",\"\",[\"p.txt\"]]",
            "back p.txt true directory",
            "DONE",
        ]
    );
}
