//! Service workers: registration, lifecycle, fetch interception, the Cache
//! API inside the worker, updates, clients and persistence (requirement
//! API-006).

use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rustomium_bindings::workers::service::{RegistrationStore, ServiceWorkers, SwState};
use rustomium_bindings::workers::{ScriptRequest, ScriptResponse, WorkerEnvironment};
use rustomium_bindings::{NetRequest, NetResponse};
use rustomium_script::workers::MemoryEnvironment;
use rustomium_script::{Page, PageOptions};
use rustomium_storage::service_workers::SwRecord;
use rustomium_storage::{LocalBackend, StorageBackend};

const ORIGIN: &str = "https://a.test";

/// A memory environment whose workers share one storage backend with the
/// page (for the Cache API).
#[derive(Debug)]
struct Env {
    files: MemoryEnvironment,
    storage: Arc<LocalBackend>,
}

#[derive(Debug)]
struct Shared(Arc<LocalBackend>);

impl StorageBackend for Shared {
    fn call(&self, call: rustomium_storage::protocol::Call) -> rustomium_storage::protocol::Reply {
        self.0.call(call)
    }
    fn post(&self, post: rustomium_storage::protocol::Post) {
        self.0.post(post);
    }
    fn poll_event(&self) -> Option<rustomium_storage::protocol::Event> {
        self.0.poll_event()
    }
    fn allows(&self, origin: &str) -> bool {
        self.0.allows(origin)
    }
}

impl WorkerEnvironment for Env {
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        self.files.fetch_script(request)
    }
    fn net(&self, client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        self.files.net(client_url, request)
    }
    fn storage(&self) -> Option<Rc<dyn StorageBackend>> {
        Some(Rc::new(Shared(self.storage.clone())))
    }
}

#[derive(Debug, Default)]
struct MemoryStore(Mutex<Vec<(String, SwRecord)>>);

impl RegistrationStore for MemoryStore {
    fn load(&self, origin: &str) -> Vec<SwRecord> {
        self.0
            .lock()
            .expect("lock")
            .iter()
            .filter(|(o, _)| o == origin)
            .map(|(_, r)| r.clone())
            .collect()
    }
    fn save(&self, origin: &str, record: SwRecord) {
        let mut v = self.0.lock().expect("lock");
        v.retain(|(_, r)| r.scope != record.scope);
        v.push((origin.to_owned(), record));
    }
    fn delete(&self, _origin: &str, scope: &str) {
        self.0
            .lock()
            .expect("lock")
            .retain(|(_, r)| r.scope != scope);
    }
}

fn page(env: &Arc<Env>, store: Option<Arc<MemoryStore>>) -> Page {
    let mut page = Page::new(PageOptions {
        url: format!("{ORIGIN}/app/index.html"),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(400_000_000));
    let e: Arc<dyn WorkerEnvironment> = env.clone();
    page.set_worker_environment(Some(e));
    let backend: Rc<dyn StorageBackend> = Rc::new(Shared(env.storage.clone()));
    rustomium_bindings::storage::set_backend(page.env(), Some(backend));
    if let Some(store) = store {
        let s: Arc<dyn RegistrationStore> = store;
        ServiceWorkers::of(&page.agent().cluster()).set_store(Some(s));
    }
    page
}

fn env(files: &[(&str, &str)]) -> Arc<Env> {
    let e = Env {
        files: MemoryEnvironment::new(),
        storage: Arc::new(LocalBackend::temporary().expect("temporary profile")),
    };
    for (path, body) in files {
        e.files.insert(
            &format!("{ORIGIN}/{path}"),
            "text/javascript",
            body.as_bytes(),
        );
    }
    Arc::new(e)
}

/// Runs `html` until the page logs `DONE`; returns the log.
fn run(page: &mut Page, html: &str) -> Vec<String> {
    page.load(html, 60_000.0);
    pump_until(page, "DONE")
}

fn pump_until(page: &mut Page, marker: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        for m in page.take_console() {
            out.push(m.text);
        }
        if out.iter().any(|l| l == marker) || Instant::now() > deadline {
            break;
        }
        page.agent().inbox.wait(Some(Duration::from_millis(20)));
        page.run_virtual(60_000.0);
    }
    out
}

fn text(out: &[String]) -> String {
    out.join("\n")
}

fn fetch_via(
    registry: &ServiceWorkers,
    version: u64,
    url: &str,
) -> Option<Result<NetResponse, String>> {
    let (tx, rx) = mpsc::channel();
    registry.dispatch_fetch(
        version,
        NetRequest {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            mode: "navigate".into(),
            credentials: "include".into(),
            cache: String::new(),
            client: String::new(),
            origin: String::new(),
        },
        String::new(),
        true,
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    rx.recv_timeout(Duration::from_secs(20)).expect("an answer")
}

const SHELL_SW: &str = r#"
const SHELL = '<!doctype html><title>offline shell</title>';
self.addEventListener('install', (e) => {
  e.waitUntil(caches.open('shell').then((c) => c.put(new Request('/app/index.html'), new Response(SHELL, { headers: { 'content-type': 'text/html' } }))));
});
self.addEventListener('activate', (e) => e.waitUntil(Promise.resolve()));
self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  if (url.pathname === '/app/passthrough') return;
  if (url.pathname === '/app/error') { e.respondWith(Promise.reject(new Error('nope'))); return; }
  e.respondWith(caches.match(e.request).then((r) => r || new Response('generated ' + url.pathname + ' ' + e.request.mode, { status: 201, headers: { 'x-sw': '1' } })));
});
self.addEventListener('message', (e) => {
  self.clients.matchAll({ includeUncontrolled: true }).then((list) => {
    for (const c of list) c.postMessage('echo ' + e.data + ' from ' + (e.source && e.source.type));
  });
});
"#;

#[test]
fn register_install_activate_and_fetch_interception() {
    let env = env(&[("app/sw.js", SHELL_SW)]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        const states = [];
        navigator.serviceWorker.register('sw.js').then((reg) => {
          console.log('scope ' + reg.scope + ' ' + (reg instanceof ServiceWorkerRegistration));
          const w = reg.installing;
          console.log('installing ' + (w && w.state) + ' ' + (w && w.scriptURL));
          w.onstatechange = () => { states.push(w.state); };
          return navigator.serviceWorker.ready;
        }).then((reg) => {
          setTimeout(() => {
            console.log('ready ' + reg.active.state + ' states ' + states.join(','));
            return navigator.serviceWorker.getRegistration().then((r) => {
              console.log('same object ' + (r === reg));
              console.log('DONE');
            });
          }, 50);
        }).catch((e) => { console.log('error ' + e); console.log('DONE'); });
        </script>"#,
    );
    let t = text(&out);
    assert!(t.contains("scope https://a.test/app/ true"), "{t}");
    assert!(
        t.contains("installing installing https://a.test/app/sw.js"),
        "{t}"
    );
    assert!(
        t.contains("ready activated states installed,activating,activated"),
        "{t}"
    );
    assert!(t.contains("same object true"), "{t}");

    let registry = ServiceWorkers::of(&page.agent().cluster());
    let regs = registry.registrations();
    assert_eq!(regs.len(), 1);
    assert_eq!(
        regs[0].active.as_ref().map(|w| w.state),
        Some(SwState::Activated)
    );
    let version = registry
        .controller_for_navigation("https://a.test/app/index.html")
        .expect("controls the scope");
    assert_eq!(
        registry.controller_for_navigation("https://a.test/other"),
        None
    );

    // The shell comes from the cache the worker filled while installing.
    let r = fetch_via(&registry, version, "https://a.test/app/index.html")
        .expect("handled")
        .expect("a response");
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        "<!doctype html><title>offline shell</title>"
    );
    // Generated responses keep status and headers.
    let r = fetch_via(&registry, version, "https://a.test/app/x")
        .expect("handled")
        .expect("a response");
    assert_eq!(
        (r.status, String::from_utf8_lossy(&r.body).into_owned()),
        (201, "generated /app/x navigate".to_owned())
    );
    assert!(r.headers.iter().any(|(k, v)| k == "x-sw" && v == "1"));
    // No respondWith(): network fallback. A rejected respondWith(): an error.
    assert!(fetch_via(&registry, version, "https://a.test/app/passthrough").is_none());
    assert!(matches!(
        fetch_via(&registry, version, "https://a.test/app/error"),
        Some(Err(_))
    ));
}

#[test]
fn messages_flow_between_pages_and_service_workers() {
    let env = env(&[("app/sw.js", SHELL_SW)]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        navigator.serviceWorker.onmessage = (e) => { console.log(e.data + ' ' + (e.source instanceof ServiceWorker)); console.log('DONE'); };
        navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready).then((reg) => {
          reg.active.postMessage('hi');
        });
        </script>"#,
    );
    assert!(
        text(&out).contains("echo hi from window true"),
        "{}",
        text(&out)
    );
}

#[test]
fn updates_compare_bytes_and_skip_waiting_with_claim() {
    let v1 = "self.addEventListener('fetch', () => {}); self.oninstall = () => {};";
    let env = env(&[("app/sw.js", v1)]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        let reg;
        navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready).then((r) => {
          reg = r;
          const first = reg.active;
          // Same bytes: no new worker.
          return reg.update().then(() => {
            console.log('after identical update ' + (reg.installing === null) + ' ' + (reg.active === first));
            console.log('DONE');
          });
        });
        </script>"#,
    );
    assert!(
        text(&out).contains("after identical update true true"),
        "{}",
        text(&out)
    );

    // A changed script installs, skips waiting and claims the page.
    env.files.insert(
        &format!("{ORIGIN}/app/sw.js"),
        "text/javascript",
        &b"self.oninstall = () => self.skipWaiting(); self.onactivate = (e) => e.waitUntil(self.clients.claim()); self.onfetch = () => {};"[..],
    );
    page.eval(
        r#"
        navigator.serviceWorker.oncontrollerchange = () => {
          console.log('controllerchange ' + navigator.serviceWorker.controller.state);
          console.log('UPDATED');
        };
        reg.onupdatefound = () => console.log('updatefound ' + reg.installing.state);
        reg.update();
        "#,
    )
    .expect("eval");
    let out = pump_until(&mut page, "UPDATED");
    let t = text(&out);
    assert!(t.contains("updatefound installing"), "{t}");
    assert!(t.contains("controllerchange activat"), "{t}");
}

#[test]
fn unregister_removes_the_registration() {
    let env = env(&[("app/sw.js", "self.onfetch = () => {};")]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        navigator.serviceWorker.register('sw.js').then((reg) => navigator.serviceWorker.ready.then(() => reg.unregister()))
          .then((ok) => { console.log('unregistered ' + ok); return navigator.serviceWorker.getRegistration(); })
          .then((r) => { console.log('after ' + r); console.log('DONE'); });
        </script>"#,
    );
    let t = text(&out);
    assert!(t.contains("unregistered true"), "{t}");
    assert!(t.contains("after undefined"), "{t}");
}

#[test]
fn registration_errors() {
    let env = env(&[
        ("app/bad.js", "throw new Error('install fails');"),
        ("app/syntax.js", "this is bad"),
        ("app/sw.js", "// fine"),
        ("app/allowed.js", "// fine"),
    ]);
    // The maximum scope (checked once the script arrived) is the script's
    // directory, or its Service-Worker-Allowed header.
    env.files
        .allow_scope(&format!("{ORIGIN}/app/allowed.js"), "/");
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        const sw = navigator.serviceWorker;
        const log = (p, what) => p.then((r) => console.log(what + ' ok ' + !!r), (e) => console.log(what + ' ' + e.name));
        Promise.all([
          log(sw.register('missing.js'), 'missing'),
          log(sw.register('https://b.test/sw.js'), 'cross-origin'),
          log(sw.register('sw.js', { scope: '/' }), 'scope above script'),
          log(sw.register('ftp://a.test/sw.js'), 'scheme'),
          log(sw.register('syntax.js', { scope: 'syn/' }), 'syntax'),
          log(sw.register('allowed.js', { scope: '/allowed/' }), 'allowed by header'),
        ]).then(() => console.log('DONE'));
        </script>"#,
    );
    let t = text(&out);
    assert!(t.contains("missing TypeError"), "{t}");
    assert!(t.contains("cross-origin SecurityError"), "{t}");
    assert!(t.contains("scope above script SecurityError"), "{t}");
    assert!(t.contains("scheme TypeError"), "{t}");
    assert!(t.contains("allowed by header ok true"), "{t}");
}

#[test]
fn registrations_persist_and_run_offline_from_the_stored_script() {
    let store = Arc::new(MemoryStore::default());
    let env1 = env(&[("app/sw.js", SHELL_SW)]);
    let mut first = page(&env1, Some(store.clone()));
    let out = run(
        &mut first,
        "<script>navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready).then(() => console.log('DONE'));</script>",
    );
    assert!(out.contains(&"DONE".to_owned()), "{}", text(&out));
    let saved = store.load(ORIGIN);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].scope, "https://a.test/app/");
    assert!(saved[0].script.2.contains("offline shell"));
    drop(first);

    // A new renderer (cluster) without the network: the stored script runs
    // and serves the shell from the cache (same profile storage).
    let offline = Arc::new(Env {
        files: MemoryEnvironment::new(),
        storage: env1.storage.clone(),
    });
    let second = page(&offline, Some(store.clone()));
    let registry = ServiceWorkers::of(&second.agent().cluster());
    let version = registry
        .controller_for_navigation("https://a.test/app/index.html")
        .expect("the stored registration controls the page");
    let r = fetch_via(&registry, version, "https://a.test/app/index.html")
        .expect("handled")
        .expect("a response");
    assert!(String::from_utf8_lossy(&r.body).contains("offline shell"));
}

#[test]
fn stuck_events_terminate_the_worker_and_fetches_fall_back() {
    // A fetch handler stuck in a loop: after the event timeout the worker
    // is terminated and the fetch falls back to the network.
    let sw = "self.oninstall = () => {}; self.onfetch = (e) => { if (e.request.url.endsWith('/loop')) for (;;) {} e.respondWith(new Response('fine')); };";
    let env = env(&[("app/sw.js", sw)]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        "<script>navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready).then(() => console.log('DONE'));</script>",
    );
    assert!(out.contains(&"DONE".to_owned()), "{}", text(&out));
    let registry = ServiceWorkers::of(&page.agent().cluster());
    registry.set_event_timeout(Duration::from_millis(500));
    let version = registry
        .controller_for_navigation("https://a.test/app/index.html")
        .expect("controls the scope");
    let started = Instant::now();
    assert!(fetch_via(&registry, version, "https://a.test/app/loop").is_none());
    assert!(started.elapsed() < Duration::from_secs(15));
    // The worker starts again for the next event.
    let r = fetch_via(&registry, version, "https://a.test/app/ok")
        .expect("handled")
        .expect("a response");
    assert_eq!(String::from_utf8_lossy(&r.body), "fine");

    // An install handler stuck in a loop: the registration fails.
    env.files.insert(
        &format!("{ORIGIN}/app/stuck.js"),
        "text/javascript",
        &b"self.oninstall = () => { for (;;) {} };"[..],
    );
    page.eval(
        r#"
        navigator.serviceWorker.register('stuck.js', { scope: 'stuck/' }).then((reg) => {
          const w = reg.installing;
          w.onstatechange = () => { if (w.state === 'redundant') console.log('STUCK REDUNDANT'); };
        });
        "#,
    )
    .expect("eval");
    let out = pump_until(&mut page, "STUCK REDUNDANT");
    assert!(
        out.contains(&"STUCK REDUNDANT".to_owned()),
        "{}",
        text(&out)
    );
}

#[test]
fn navigation_preload_feeds_the_preload_response() {
    let sw = r#"
self.oninstall = () => {};
self.onactivate = (e) => e.waitUntil(self.registration.navigationPreload.enable()
  .then(() => self.registration.navigationPreload.setHeaderValue('hello')));
self.onfetch = (e) => {
  e.respondWith(e.preloadResponse.then((r) => r
    ? r.text().then((t) => new Response('preloaded ' + r.status + ' ' + t))
    : new Response('no preload')));
};"#;
    let env = env(&[("app/sw.js", sw)]);
    let mut page = page(&env, None);
    let out = run(
        &mut page,
        r#"<script>
        navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready).then((reg) => {
          const check = () => reg.navigationPreload.getState().then((s) => {
            // `ready` resolves when activation starts: the activate handler
            // enables preload, then sets the header, while this polls.
            if (!s.enabled || s.headerValue === 'true') { setTimeout(check, 20); return; }
            console.log('state ' + s.enabled + ' ' + s.headerValue);
            return reg.navigationPreload.setHeaderValue('a\nb').catch((e) => console.log('bad header ' + e.name))
              .then(() => console.log('DONE'));
          });
          check();
        });
        </script>"#,
    );
    let t = text(&out);
    assert!(t.contains("state true hello"), "{t}");
    assert!(t.contains("bad header TypeError"), "{t}");
    let registry = ServiceWorkers::of(&page.agent().cluster());
    let version = registry
        .controller_for_navigation("https://a.test/app/index.html")
        .expect("controls the scope");
    assert_eq!(
        registry.navigation_preload(version).as_deref(),
        Some("hello")
    );
    // The embedder fetches the navigation in parallel and hands the
    // response over; the worker answers from it.
    let (tx, rx) = mpsc::channel();
    let token = registry
        .dispatch_fetch_with_preload(
            version,
            NetRequest {
                method: "GET".into(),
                url: "https://a.test/app/page".into(),
                mode: "navigate".into(),
                credentials: "include".into(),
                ..NetRequest::default()
            },
            String::new(),
            true,
            true,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        )
        .expect("dispatched");
    registry.deliver_preload(
        token,
        Some(NetResponse {
            status: 200,
            status_text: "OK".into(),
            url: "https://a.test/app/page".into(),
            kind: "basic".into(),
            body: b"from the network".to_vec(),
            ..NetResponse::default()
        }),
    );
    let r = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("an answer")
        .expect("handled")
        .expect("a response");
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        "preloaded 200 from the network"
    );
}
