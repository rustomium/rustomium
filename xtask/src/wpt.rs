//! Headless WPT testharness.js runner (`cargo xtask wpt [filter]`).
//!
//! Each test (`.html`/`.htm`, and the window variant of `.any.js` /
//! `.window.js`) is loaded through the HTML parser and the script runtime
//! (`rustomium_script::Page`, no layout or rendering) at a
//! `http://web-platform.test:8000/` URL. Subresources (`/resources/…`,
//! `/common/…`, test-relative scripts) are served from the WPT checkout,
//! except `/resources/testharnessreport.js`, which is replaced by a reporter
//! that serializes the results through `console.log`. Timers run on
//! virtual time, and every test has a step budget (its timeout).
//!
//! Every subtest is one result id, `dom/nodes/Node-appendChild.html#<name>`.
//! A test file with variants (`<meta name=variant content="?…">`, or
//! `// META: variant=?…` in `.js` tests) runs once per variant, at its URL
//! with the variant's query, as wptrunner does; its ids carry the variant
//! (`editing/run/bold.html?1-1000#<name>`). Files without variants keep
//! their plain ids.
//! A test that produces no results (harness error, budget exhausted, crash)
//! is recorded as a single failing id without `#`. XML tests (`.xhtml`,
//! `.xml`, `.svg`) are parsed with the XML parser and their scripts run in
//! document order after parsing. Expectations:
//! `tests/expectations/wpt.txt`.
//!
//! Tests come from [`DIRS`] and, recursively, [`TREES`] (all of `css/`,
//! `svg/`, `dom/`, `html/dom` and the Interop focus areas). They run in
//! worker processes (see [`crate::pool`]), so a native crash or hang costs
//! one test file, not the run. The summary
//! (`target/conformance/wpt.json`) and the printed tables give pass rates
//! per area ([`report::area_of`]) and per Interop focus area; crashes are
//! listed in `target/conformance/wpt-crashes.txt`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use rustomium_bindings::workers::storage_router::StorageRouter;
use rustomium_script::{
    CorsSetting, FetchId, FetchResponse, Host, Page, PageOptions, ScriptOptions,
};
use serde_json::Value;

use crate::report::{self, Options, Outcome};
use crate::suites::{self, WPT};
use crate::wpt_sub::{Escape, substitute};

/// Directories run by default.
const DIRS: &[&str] = &[
    "dom/nodes",
    "dom/events",
    "custom-elements",
    "custom-elements/parser",
    "custom-elements/reactions",
    "custom-elements/state",
    "custom-elements/upgrading",
    "shadow-dom",
    "shadow-dom/declarative",
    "shadow-dom/untriaged/events/event-dispatch",
    "shadow-dom/untriaged/events/event-retargeting",
    "shadow-dom/untriaged/shadow-trees/upper-boundary-encapsulation",
    // Forms (rustomium-forms).
    "html/semantics/forms",
    "html/semantics/forms/attributes-common-to-form-controls",
    "html/semantics/forms/constraints",
    "html/semantics/forms/form-control-infrastructure",
    "html/semantics/forms/form-submission-0",
    "html/semantics/forms/form-submission-target",
    "html/semantics/forms/resetting-a-form",
    "html/semantics/forms/textfieldselection",
    "html/semantics/forms/the-button-element",
    "html/semantics/forms/the-datalist-element",
    "html/semantics/forms/the-fieldset-element",
    "html/semantics/forms/the-form-element",
    "html/semantics/forms/the-input-element",
    "html/semantics/forms/the-label-element",
    "html/semantics/forms/the-legend-element",
    "html/semantics/forms/the-meter-element",
    "html/semantics/forms/the-optgroup-element",
    "html/semantics/forms/the-option-element",
    "html/semantics/forms/the-output-element",
    "html/semantics/forms/the-progress-element",
    "html/semantics/forms/the-select-element",
    "html/semantics/forms/the-textarea-element",
    // Web Crypto (secure context: `.https.` tests run at an https: URL).
    "WebCryptoAPI",
    "WebCryptoAPI/digest",
    "WebCryptoAPI/derive_bits_keys",
    "WebCryptoAPI/encrypt_decrypt",
    "WebCryptoAPI/generateKey",
    "WebCryptoAPI/import_export",
    "WebCryptoAPI/serialization",
    "WebCryptoAPI/sign_verify",
    "WebCryptoAPI/wrapKey_unwrapKey",
    // Frames, postMessage and structured clone.
    "html/browsers/windows",
    "html/browsers/windows/browsing-context-names",
    "html/browsers/windows/nested-browsing-contexts",
    "html/infrastructure/safe-passing-of-structured-data",
    "webmessaging",
    // CSS Font Loading.
    "css/css-font-loading",
    // Page Visibility (the page is visible; the manual tests are skipped).
    "page-visibility",
    // Permissions, notifications and the Fullscreen API (prompts are
    // answered by the browser; tests needing user activation through
    // test_driver fail).
    "permissions",
    "notifications",
    "fullscreen",
    "fullscreen/api",
    "fullscreen/model",
    // Ranges, selection, editing and the top layer.
    "dom/ranges",
    "selection",
    "selection/caret",
    "selection/contenteditable",
    "selection/shadow-dom",
    "html/semantics/popovers",
    "html/semantics/interactive-elements/the-dialog-element",
    "editing",
    "editing/other",
    "editing/plaintext-only",
    "editing/run",
    // Storage (window tests; each test file gets a fresh temporary profile).
    "IndexedDB",
    "webstorage",
    "service-workers/cache-storage",
    // Workers and service workers (dedicated and shared worker variants of
    // `.any.js` tests and `.worker.js` tests run here; see
    // `WORKER_VARIANT_DIRS`).
    "workers",
    "workers/baseurl/alpha",
    "workers/constructors/SharedWorker",
    "workers/constructors/Worker",
    "workers/examples",
    "workers/interfaces/DedicatedWorkerGlobalScope/postMessage",
    "workers/interfaces/SharedWorkerGlobalScope/name",
    "workers/interfaces/WorkerGlobalScope/close",
    "workers/interfaces/WorkerGlobalScope/location",
    "workers/interfaces/WorkerGlobalScope/onerror",
    "workers/interfaces/WorkerUtils/importScripts",
    "workers/interfaces/WorkerUtils/navigator",
    "workers/interfaces/WorkerUtils/WindowTimers",
    "workers/modules",
    "workers/multi-globals",
    "workers/semantics/encodings",
    "workers/semantics/interface-objects",
    "workers/semantics/multiple-workers",
    "workers/semantics/navigation",
    "workers/semantics/reporting-errors",
    "workers/semantics/run-a-worker",
    "workers/semantics/structured-clone",
    "workers/semantics/xhr",
    "service-workers/service-worker",
    // WebAssembly: the JS API and the Web API (streaming compilation).
    "wasm/jsapi",
    "wasm/jsapi/constructor",
    "wasm/jsapi/exception",
    "wasm/jsapi/function",
    "wasm/jsapi/functions",
    "wasm/jsapi/gc",
    "wasm/jsapi/global",
    "wasm/jsapi/instance",
    "wasm/jsapi/memory",
    "wasm/jsapi/module",
    "wasm/jsapi/table",
    "wasm/jsapi/tag",
    "wasm/serialization/module",
    "wasm/webapi",
    // Canvas 2D: `<canvas>` and OffscreenCanvas (its `.worker.js` tests
    // run in dedicated workers; see `WORKER_VARIANT_DIRS`).
    "html/canvas/element",
    "html/canvas/element/canvas-context",
    "html/canvas/element/canvas-host",
    "html/canvas/element/color-type",
    "html/canvas/element/compositing",
    "html/canvas/element/conformance-requirements",
    "html/canvas/element/drawing-images-to-the-canvas",
    "html/canvas/element/drawing-rectangles-to-the-canvas",
    "html/canvas/element/fill-and-stroke-styles",
    "html/canvas/element/filters",
    "html/canvas/element/global-hdr-headroom",
    "html/canvas/element/layers",
    "html/canvas/element/line-styles",
    "html/canvas/element/path-objects",
    "html/canvas/element/pixel-manipulation",
    "html/canvas/element/reset",
    "html/canvas/element/shadows",
    "html/canvas/element/text",
    "html/canvas/element/the-canvas-state",
    "html/canvas/element/transformations",
    "html/canvas/element/video",
    "html/canvas/element/wide-gamut-canvas",
    // Structured clone / transfer of ImageBitmap, cross-origin tainting.
    "html/canvas/element/manual/drawing-images-to-the-canvas",
    "html/canvas/element/manual/fill-and-stroke-styles",
    "html/canvas/element/manual/imagebitmap",
    "html/canvas/offscreen",
    "html/canvas/offscreen/canvas-context",
    "html/canvas/offscreen/canvas-host",
    "html/canvas/offscreen/color-type",
    "html/canvas/offscreen/compositing",
    "html/canvas/offscreen/conformance-requirements",
    "html/canvas/offscreen/drawing-images-to-the-canvas",
    "html/canvas/offscreen/drawing-rectangles-to-the-canvas",
    "html/canvas/offscreen/fill-and-stroke-styles",
    "html/canvas/offscreen/filters",
    "html/canvas/offscreen/layers",
    "html/canvas/offscreen/line-styles",
    "html/canvas/offscreen/path-objects",
    "html/canvas/offscreen/pixel-manipulation",
    "html/canvas/offscreen/reset",
    "html/canvas/offscreen/shadows",
    "html/canvas/offscreen/text",
    "html/canvas/offscreen/the-canvas-state",
    "html/canvas/offscreen/transformations",
    "html/canvas/offscreen/wide-gamut-canvas",
];

/// Directory trees run by default, recursively (in addition to [`DIRS`]):
/// all of CSS (parsing, computed values, CSSOM, `cssom-view` and the
/// script tests of every `css-*` spec), SVG, DOM, `html/dom` and the
/// Interop focus areas outside them (see [`report::INTEROP_AREAS`]).
/// Subdirectories named as in [`SKIP_DIRS`] hold helpers, not tests.
const TREES: &[&str] = &[
    // Subresource Integrity, `Integrity-Policy`, response signatures and
    // `Unencoded-Digest`.
    "subresource-integrity",
    // Content Security Policy.
    "content-security-policy",
    "css",
    "svg",
    "dom",
    "html/dom",
    "urlpattern",
    "navigation-api",
    "scroll-animations",
    "html/semantics/scripting-1/the-script-element/json-module",
    "html/semantics/scripting-1/the-script-element/css-module",
    // Intersection and resize observers (the rendering steps run their
    // observations after each animation frame).
    "intersection-observer",
    "resize-observer",
    // Web Audio (OfflineAudioContext renders on a thread; the page waits).
    "webaudio",
    // Audio Output Devices (setSinkId, selectAudioOutput).
    "audio-output",
    // Accessibility: computed roles and names through
    // `test_driver.get_computed_role/label` (`rustomium-accessibility`).
    "accname",
    "wai-aria",
    "html-aam",
    // WebRTC (signalling in the page, transport on an in-process network
    // service: loopback tests connect over real UDP).
    "webrtc",
    // Media Capture and Streams (fake devices, granted as with Chrome's
    // `--use-fake-ui-for-media-stream`).
    "mediacapture-streams",
    // Screen Capture (`getDisplayMedia`) and Capture Handle.
    "screen-capture",
    "mediacapture-handle",
    // Origins: `document.domain`, cross-origin objects, origin inheritance
    // and origin-keyed agent clusters.
    "html/browsers/origin",
    // Server-sent events (the Python handlers of `eventsource/resources`
    // are emulated by `wpt_serve`).
    "eventsource",
    // Fetch: basic requests, response bodies (streams) and aborting.
    "fetch/api/basic",
    "fetch/api/response",
    "fetch/api/abort",
    // Web Animations (the timeline, `element.animate()`, effects).
    "web-animations",
    // Focus, `inert`; UI events driven by `test_driver` input.
    "html/interaction",
    "inert",
    "uievents",
    // The Async Clipboard API and clipboard events (an in-memory
    // clipboard; `test_driver` input gives transient activation).
    "clipboard-apis",
    // Touch Events and Pointer Events (`touch-action`; touch input through
    // `test_driver.action_sequence()` with `pointerType: "touch"`).
    "touch-events",
    "pointerevents",
    // Pointer Lock (requestPointerLock with movementX/Y; the browser
    // confines the cursor).
    "pointerlock",
    // Close watchers (Esc through `test_driver`), invoker commands
    // (`commandfor`/`command`, CommandEvent).
    "close-watcher",
    "html/semantics/the-button-element",
    // The HTML Sanitizer API (`setHTML`, `parseHTML`) and Trusted Types.
    "sanitizer-api",
    "trusted-types",
    // Prioritized task scheduling (`scheduler.postTask`, `yield`).
    "scheduler",
    // The performance timeline and the entry types the engine measures.
    "performance-timeline",
    "paint-timing",
    "largest-contentful-paint",
    "layout-instability",
    "longtask-timing",
    "event-timing",
    "resource-timing",
    "navigation-timing",
    // Web Locks, Media Session, Screen Wake Lock, Vibration, Web Share.
    "web-locks",
    "mediasession",
    "screen-wake-lock",
    "vibration",
    "web-share",
    // Gamepad (no pads in WPT runs: the API surface, the permissions
    // policy and inactive documents).
    "gamepad",
    // MediaRecorder and element capture (`canvas.captureStream()`; the
    // encoders run in process, as the senders do).
    "mediacapture-record",
    "mediacapture-fromelement",
    // WebCodecs (codecs in process; window and dedicated worker variants).
    "webcodecs",
    // The File System Standard (origin private file systems) and File
    // System Access (pickers; the manual tests are not run).
    "fs",
    "file-system-access",
    // Credential Management and WebAuthn (virtual authenticators through
    // `test_driver`).
    "credential-management",
    "webauthn",
];

/// Directory names never searched below [`TREES`] (as in the WPT
/// manifest: helper pages, references and tooling, not tests).
const SKIP_DIRS: &[&str] = &[
    "support",
    "resources",
    "reference",
    "references",
    "tools",
    "crashtests",
];

/// The directories to collect tests from: [`DIRS`], then every directory
/// below [`TREES`], each once.
fn test_dirs(root: &Path) -> Result<Vec<String>, String> {
    fn walk(root: &Path, dir: &str, out: &mut Vec<String>) -> Result<(), String> {
        out.push(dir.to_owned());
        let full = root.join(dir);
        let mut subdirs: Vec<String> = std::fs::read_dir(&full)
            .map_err(|e| format!("cannot read {}: {e}", full.display()))?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.') && !SKIP_DIRS.contains(&n.as_str()))
            .collect();
        subdirs.sort();
        for d in subdirs {
            walk(root, &format!("{dir}/{d}"), out)?;
        }
        Ok(())
    }
    // Another checkout (`WPT_ROOT`) may hold only some of the directories.
    let partial = std::env::var_os("WPT_ROOT").is_some();
    let mut out: Vec<String> = DIRS
        .iter()
        .filter(|d| !partial || root.join(d).is_dir())
        .map(|d| (*d).to_owned())
        .collect();
    for tree in TREES {
        // A checkout made before a tree was added to the sparse list.
        if !root.join(tree).is_dir() {
            if partial {
                continue;
            }
            eprintln!("xtask: {tree} is not checked out; run `cargo xtask fetch wpt`");
            continue;
        }
        walk(root, tree, &mut out)?;
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| seen.insert(d.clone()));
    Ok(out)
}

/// Directories whose `.any.js` tests also run in their worker globals
/// (`.any.worker.html`, `.any.sharedworker.html`) and whose `.worker.js`
/// tests run (`.worker.html`), as wptserve generates them.
const WORKER_VARIANT_DIRS: &[&str] = &[
    "workers",
    "webmessaging",
    "service-workers/service-worker",
    "wasm",
    "html/canvas/offscreen",
    "eventsource",
    "fetch/api",
    "subresource-integrity",
    "content-security-policy",
    "scheduler",
    "web-locks",
    "webcodecs",
    // Synchronous access handles exist in dedicated workers only.
    "fs",
];

fn worker_variants(dir: &str) -> bool {
    WORKER_VARIANT_DIRS
        .iter()
        .any(|d| dir == *d || dir.starts_with(&format!("{d}/")))
}

/// Steps per test file (the per-test timeout).
pub(crate) const STEP_BUDGET: u64 = 400_000_000;

/// Wall-clock limit per test file (`WPT_FILE_TIMEOUT_SECS` overrides it).
/// The step budget alone does not bound a test whose tasks are cheap but
/// endless (e.g. two windows bouncing `postMessage` forever).
const FILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn file_timeout() -> std::time::Duration {
    std::env::var("WPT_FILE_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(FILE_TIMEOUT, std::time::Duration::from_secs)
}

/// Sets `flag` once `limit` has elapsed, unless the returned guard is
/// dropped first.
pub(crate) fn watchdog(
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    limit: std::time::Duration,
) -> std::sync::mpsc::Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    tx
}

pub(crate) const ORIGIN: &str = "http://web-platform.test:8000";
/// Tests named `*.https.*` run in a secure context (as wptserve serves
/// them over HTTPS); nothing is actually encrypted here.
const HTTPS_ORIGIN: &str = "https://web-platform.test:8443";

const REPORTER: &str = r#"
(function () {
  if (typeof setup === "function") { setup({ output: false }); }
  add_completion_callback(function (tests, status) {
    var out = { status: status.status, message: status.message || null, tests: [] };
    for (var i = 0; i < tests.length; i++) {
      var t = tests[i];
      out.tests.push([String(t.name), t.status, t.message === undefined || t.message === null ? null : String(t.message)]);
    }
    console.log("__WPT_RESULTS__" + JSON.stringify(out));
  });
})();
"#;

#[derive(Debug)]
pub(crate) struct WptHost {
    pub(crate) root: PathBuf,
    /// The page's URL.
    pub(crate) url: String,
    /// The page's agent, once it is there (its service workers).
    pub(crate) agent: AgentSlot,
    /// The last document of a frame that could not be served, and how often
    /// it was asked for.
    pub(crate) missing: (String, u32),
}

/// The agent of a page that is made after its host.
pub(crate) type AgentSlot =
    std::rc::Rc<std::cell::OnceCell<std::rc::Rc<rustomium_bindings::workers::AgentContext>>>;

/// The policies of a response.
fn policies_of(served: &crate::wpt_serve::Served) -> rustomium_bindings::policies::Policies {
    rustomium_bindings::policies::Policies::from_headers(&served.url, &|name| served.combined(name))
}

/// What a service worker answered to the request of a script.
enum FromWorker {
    /// Nothing the page may run.
    Failed,
    /// The script.
    Text(String),
    /// The opaque response to a request of this URL.
    Opaque(String),
}

impl WptHost {
    /// Asks the service worker that controls the document at
    /// `options.client`, if any, for a script (as the renderer does):
    /// `None` when the network is to be asked.
    fn ask_worker(&self, url: &str, options: ScriptOptions<'_>) -> Option<FromWorker> {
        use rustomium_bindings::workers::service::ServiceWorkers;
        let agent = self.agent.get().filter(|_| url.starts_with("http"))?;
        let registry = ServiceWorkers::of(&agent.cluster());
        let inbox = agent.inbox.id();
        let (version, client) = if options.client == self.url {
            let client = registry.client_id_of_agent(inbox).unwrap_or_default();
            (registry.controller_of_agent(inbox)?, client)
        } else {
            let (client, version) = registry.client_of_agent_url(inbox, options.client)?;
            (version?, client)
        };
        let request = rustomium_script::NetRequest {
            method: "GET".into(),
            url: url.to_owned(),
            mode: match options.cors {
                CorsSetting::NoCors => "no-cors",
                _ => "cors",
            }
            .into(),
            credentials: match options.cors {
                CorsSetting::Anonymous => "same-origin",
                _ => "include",
            }
            .into(),
            integrity: options.integrity.to_owned(),
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let requested = request.url.clone();
        let answer = Box::new(move |r| {
            let _ = tx.send(r);
        });
        registry.dispatch_fetch(version, request, client, false, answer);
        let answer = rx.recv_timeout(std::time::Duration::from_secs(5)).ok()??;
        let Ok(r) = answer else {
            return Some(FromWorker::Failed);
        };
        if rustomium_bindings::csp::answer_refused(options.csp, &requested, &r) {
            return Some(FromWorker::Failed);
        }
        if r.kind == "opaque" {
            return Some(match options.cors {
                CorsSetting::NoCors => FromWorker::Opaque(r.source),
                _ => FromWorker::Failed,
            });
        }
        let intact = rustomium_bindings::integrity::matches(options.integrity, &r.body);
        Some(if (200..300).contains(&r.status) && intact {
            FromWorker::Text(String::from_utf8_lossy(&r.body).into_owned())
        } else {
            FromWorker::Failed
        })
    }

    pub(crate) fn path_for(&self, url: &str) -> Option<PathBuf> {
        // Every `*.web-platform.test` origin (other subdomains and ports
        // stand in for cross-origin servers) serves the checkout.
        let after_scheme = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))?;
        let slash = after_scheme.find('/').unwrap_or(after_scheme.len());
        let host = after_scheme[..slash].split(':').next().unwrap_or("");
        if !host.ends_with("web-platform.test") {
            return None;
        }
        let rest = &after_scheme[slash..];
        let rest = rest.split(['?', '#']).next()?;
        // wptserve's alias: the WebIDL parser idlharness.js needs
        // (`WebIDL2`) lives in `resources/webidl2/lib/` upstream.
        let rest = if rest == "/resources/WebIDLParser.js" {
            "/resources/webidl2/lib/webidl2.js"
        } else {
            rest
        };
        let mut path = self.root.clone();
        for seg in rest.split('/').filter(|s| !s.is_empty()) {
            if seg == ".." {
                path.pop();
            } else if seg != "." {
                path.push(seg);
            }
        }
        path.starts_with(&self.root).then_some(path)
    }
}

/// <https://fetch.spec.whatwg.org/#should-response-to-request-be-blocked-due-to-mime-type?>
fn blocked_script_type(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    let essence = essence.to_ascii_lowercase();
    ["audio/", "image/", "video/"]
        .iter()
        .any(|t| essence.starts_with(t))
        || essence == "text/csv"
}

/// How often in a row a document of a frame that is not there, or that only
/// a handler could make, is answered (some tests ask 62 times).
const MAX_MISSING: u32 = 100;

impl Host for WptHost {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if path == format!("{ORIGIN}/resources/testharnessreport.js")
            || path == format!("{HTTPS_ORIGIN}/resources/testharnessreport.js")
        {
            crate::wpt_timing::replaced(url, REPORTER.len());
            return FetchResponse::Ready(REPORTER.to_owned());
        }
        // The runner's own testdriver vendor file (see `wpt_serve::serve`).
        if path.ends_with("/resources/testdriver-vendor.js")
            && let Some(s) = crate::wpt_serve::serve(&self.root, url)
        {
            return FetchResponse::Ready(String::from_utf8_lossy(&s.body).into_owned());
        }
        match self
            .path_for(url)
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            Some(s) if path.contains(".sub.") => {
                FetchResponse::Ready(substitute(&s, url, Escape::for_path(path)))
            }
            Some(s) => FetchResponse::Ready(s),
            None => FetchResponse::Failed,
        }
    }

    fn fetch_script(
        &mut self,
        url: &str,
        id: FetchId,
        options: ScriptOptions<'_>,
    ) -> FetchResponse {
        crate::wpt_timing::take();
        let path = url.split(['?', '#']).next().unwrap_or(url);
        // (What the runner replaces is no resource of the server.)
        if path.ends_with("/resources/testharnessreport.js") {
            return self.fetch(url, id);
        }
        let worker = self.ask_worker(url, options);
        let url = match &worker {
            None => url,
            Some(FromWorker::Failed) => return FetchResponse::Failed,
            Some(FromWorker::Text(text)) => return FetchResponse::Ready(text.clone()),
            Some(FromWorker::Opaque(url)) => url,
        };
        let served = crate::wpt_serve::subresource(
            &self.root,
            options.origin,
            url,
            options.cors,
            options.integrity,
            options.csp,
            if options.kind == rustomium_script::ModuleType::Json {
                "application/json,*/*;q=0.5"
            } else {
                "*/*"
            },
        );
        if served.is_some() && options.cors != CorsSetting::NoCors {
            crate::wpt_timing::shared();
        }
        match served {
            // "Should response to request be blocked due to its MIME type?"
            Some(s)
                if match options.kind {
                    rustomium_script::ModuleType::Json => {
                        rustomium_script::workers::is_json_mime(&s.content_type())
                    }
                    rustomium_script::ModuleType::Text => true,
                    rustomium_script::ModuleType::Script => !blocked_script_type(&s.content_type()),
                } =>
            {
                FetchResponse::Ready(String::from_utf8_lossy(&s.body).into_owned())
            }
            _ => FetchResponse::Failed,
        }
    }

    fn take_timing(&mut self) -> Option<Box<rustomium_base::load_timing::LoadTiming>> {
        crate::wpt_timing::take()
    }

    fn fetch_frame(&mut self, url: &str, id: FetchId) -> FetchResponse {
        self.fetch_frame_with(url, id, rustomium_script::FrameOptions::default())
    }

    fn fetch_frame_with(
        &mut self,
        url: &str,
        id: FetchId,
        options: rustomium_script::FrameOptions,
    ) -> FetchResponse {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if path.ends_with("/dom/nodes/encoding.py") {
            return encoding_document(url);
        }
        let guard = options.csp.as_deref();
        let form = options.submission.as_deref();
        let served = crate::wpt_serve::serve_submission(&self.root, &self.url, url, guard, form);
        let Some(served) = served else {
            // A file that is not there has a page that says so.
            let target = crate::wpt_timing::target(url);
            let response = if target == url {
                self.fetch(url, id)
            } else {
                FetchResponse::Failed
            };
            let ours = target.starts_with("http") && crate::wpt_serve::listens(&target);
            if matches!(response, FetchResponse::Failed) && ours {
                let path = target.split(['?', '#']).next().unwrap_or("");
                let file = self.path_for(&target).filter(|p| p.is_file());
                // (Loads are over at once here: a window whose `load` handler
                // navigates it stays, and would do so for ever.)
                if self.missing.0 != target {
                    self.missing = (target.clone(), 0);
                }
                self.missing.1 += 1;
                if self.missing.1 > MAX_MISSING {
                    return FetchResponse::Document(Box::new(
                        rustomium_script::FrameDocument::none(
                            target,
                            rustomium_script::FrameContent::Stays,
                        ),
                    ));
                }
                // (What a handler that is there would say is not known.)
                if path.ends_with(".py") && file.is_some() {
                    return FetchResponse::Document(Box::new(rustomium_script::FrameDocument {
                        content_type: Some("text/html".into()),
                        ..rustomium_script::FrameDocument::new(target, "")
                    }));
                }
                let text = r#"{"error": {"code": 404, "message": ""}}"#;
                return FetchResponse::Document(Box::new(rustomium_script::FrameDocument {
                    content_type: Some("text/html".into()),
                    error_status: true,
                    ..rustomium_script::FrameDocument::new(target, text)
                }));
            }
            // (It fails at once here, where the page would first see the blank
            // document.)
            if matches!(response, FetchResponse::Failed) && target.starts_with("data:") {
                return FetchResponse::Document(Box::new(rustomium_script::FrameDocument::none(
                    target,
                    rustomium_script::FrameContent::Stays,
                )));
            }
            return response;
        };
        if served.refused {
            return FetchResponse::Failed;
        }
        let mut headers = rustomium_net::Headers::new();
        for (name, value) in &served.headers {
            headers.append(name, value.as_str());
        }
        let charset = charset_of(&served);
        let fragment = url.split_once('#').map(|(_, f)| f);
        let url = match fragment {
            Some(f) if !served.url.contains('#') => format!("{}#{f}", served.url),
            _ => served.url,
        };
        let (mut document, _, download) = rustomium_renderer::answer::frame_document(
            served.status,
            &headers,
            url,
            served.body.clone(),
            &options.ancestors,
        );
        if document.content == rustomium_script::FrameContent::Page
            && document.content_type.as_deref() == Some("text/html")
            && charset.is_none()
        {
            (document.source, document.encoding) = decode_html(&served.body);
        }
        if download.is_some() {
            crate::wpt_timing::take();
        }

        FetchResponse::Document(Box::new(document))
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        let origin = crate::wpt_serve::origin_of(&self.url).unwrap_or_default();
        let client = self.url.clone();
        self.fetch_script_sync(
            url,
            ScriptOptions {
                origin: &origin,
                client: &client,
                kind: rustomium_script::ModuleType::Script,
                cors: CorsSetting::Anonymous,
                integrity: "",
                csp: None,
            },
        )
    }

    fn fetch_script_sync(&mut self, url: &str, options: ScriptOptions<'_>) -> Option<String> {
        match self.fetch_script(url, FetchId(0), options) {
            FetchResponse::Ready(s) => Some(s),
            _ => None,
        }
    }
}

/// `dom/nodes/encoding.py?label=…` (Python, emulated): a document declaring
/// the label in `<meta charset>`, decoded as a renderer would (the encoding
/// becomes `document.characterSet`).
fn encoding_document(url: &str) -> FetchResponse {
    let query = url.split('#').next().unwrap_or(url);
    let query = query.split_once('?').map_or("", |(_, q)| q);
    let label = query
        .split('&')
        .find_map(|p| p.strip_prefix("label="))
        .map(crate::wpt_serve::percent_decode)
        .unwrap_or_default();
    let escaped = label
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;");
    let bytes = format!("<!doctype html><meta charset=\"{escaped}\">").into_bytes();
    let sniffed = rustomium_renderer::encoding::sniff_html(&bytes, None);
    let (text, _, _) = sniffed.encoding.decode(&bytes);
    FetchResponse::Document(Box::new(rustomium_script::FrameDocument {
        encoding: (sniffed.encoding != encoding_rs::UTF_8).then(|| sniffed.encoding.name()),
        ..rustomium_script::FrameDocument::new(url, text.into_owned())
    }))
}

/// The encoding the `Content-Type` of a response names.
fn charset_of(served: &crate::wpt_serve::Served) -> Option<&'static encoding_rs::Encoding> {
    let content_type = served.header("content-type")?.to_ascii_lowercase();
    let (_, charset) = content_type.split_once("charset=")?;
    let charset = charset.split(';').next()?.trim().trim_matches(['"', '\'']);
    encoding_rs::Encoding::for_label(charset.as_bytes())
}

/// The text of an HTML file and, when it declares a legacy encoding (a BOM
/// or `<meta charset>`), that encoding's name; otherwise the bytes are
/// read as UTF-8.
fn decode_html(bytes: &[u8]) -> (String, Option<&'static str>) {
    use rustomium_renderer::encoding::{EncodingSource, sniff_html};
    let sniffed = sniff_html(bytes, None);
    if matches!(
        sniffed.source,
        EncodingSource::Bom | EncodingSource::MetaPrescan
    ) && sniffed.encoding != encoding_rs::UTF_8
    {
        let (text, _, _) = sniffed.encoding.decode(bytes);
        let encoding = sniffed.encoding.output_encoding();
        return (
            text.into_owned(),
            (encoding != encoding_rs::UTF_8).then(|| sniffed.encoding.name()),
        );
    }
    (String::from_utf8_lossy(bytes).into_owned(), None)
}

#[derive(Debug)]
struct Job {
    /// Test id: the path relative to the WPT root (e.g. `dom/nodes/x.html`)
    /// and, for a test with variants, the variant's query
    /// (`editing/run/bold.html?1-1000`), as wptrunner names tests.
    id: String,
    /// The test's HTML.
    html: String,
}

impl Job {
    /// The test file's path (the id without its variant).
    fn path(&self) -> &str {
        self.id.split('?').next().unwrap_or(&self.id)
    }
}

/// The test ids of `id` (a test file's path) for its variants: one per
/// variant (`<path><variant>`), or `id` alone without variants. An empty
/// variant is the bare URL, as in the WPT manifest.
fn variant_ids(id: &str, variants: &[String]) -> Vec<String> {
    if variants.is_empty() {
        return vec![id.to_owned()];
    }
    variants.iter().map(|v| format!("{id}{v}")).collect()
}

/// Keeps the variants that are queries (`?…`) or empty (the bare URL),
/// each once. Fragment variants (`#…`, none in the checkout) would make
/// result ids ambiguous with subtest names and are ignored.
fn valid_variants(found: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in found {
        let v = v.trim().to_owned();
        if (v.is_empty() || (v.starts_with('?') && !v.contains('#'))) && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// The variants of an HTML test: the `content` of its
/// `<meta name="variant" content="?…">` elements, in document order.
fn html_variants(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find("<meta") {
        let start = at + i + "<meta".len();
        let Some(len) = lower[start..].find('>') else {
            break;
        };
        let end = start + len;
        at = end;
        let attrs = tag_attributes(&html[start..end]);
        let get = |n: &str| {
            attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.as_str())
        };
        if get("name").is_some_and(|n| n.eq_ignore_ascii_case("variant"))
            && let Some(c) = get("content")
        {
            found.push(c.to_owned());
        }
    }
    valid_variants(found)
}

/// The attributes of a start tag's text after its name (enough for
/// `<meta>`: quoted and unquoted values, entities not decoded except
/// `&amp;`).
fn tag_attributes(s: &str) -> Vec<(String, String)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && (b[*i].is_ascii_whitespace() || b[*i] == b'/') {
            *i += 1;
        }
    };
    loop {
        skip_ws(&mut i);
        if i >= b.len() {
            return out;
        }
        let ns = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        let name = s[ns..i].to_owned();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = s[vs..i.min(b.len())].to_owned();
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = s[vs..i].to_owned();
            }
        }
        if name.is_empty() {
            i += 1;
            continue;
        }
        out.push((name, value.replace("&amp;", "&")));
    }
}

/// The variants of an `.any.js`/`.window.js`/`.worker.js` test
/// (`// META: variant=?…` lines).
fn js_variants(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in source.lines() {
        let Some(meta) = line.trim().strip_prefix("// META:") else {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            break;
        };
        if let Some(v) = meta.trim().strip_prefix("variant=") {
            found.push(v.to_owned());
        }
    }
    valid_variants(found)
}

/// The generated HTML for `.any.js` / `.window.js` tests, or `None` if the
/// test does not run in a window.
fn wrapper_for_js(rel: &str, source: &str) -> Option<String> {
    let mut scripts = Vec::new();
    let mut title = None;
    let mut long = false;
    for line in source.lines() {
        let Some(meta) = line.trim().strip_prefix("// META:") else {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            break;
        };
        let meta = meta.trim();
        if let Some(s) = meta.strip_prefix("script=") {
            scripts.push(s.trim().to_owned());
        } else if let Some(t) = meta.strip_prefix("title=") {
            title = Some(t.trim().to_owned());
        } else if meta
            .strip_prefix("timeout=")
            .is_some_and(|t| t.trim() == "long")
        {
            long = true;
        } else if let Some(g) = meta.strip_prefix("global=")
            && rel.ends_with(".any.js")
        {
            let globals: Vec<&str> = g.split(',').map(str::trim).collect();
            if !globals
                .iter()
                .any(|g| matches!(*g, "window" | "default" | "*"))
            {
                return None;
            }
        }
    }
    let file = rel.rsplit('/').next().unwrap_or(rel);
    let mut html = String::from("<!doctype html>\n<meta charset=utf-8>\n");
    if let Some(t) = title {
        html.push_str(&format!("<title>{t}</title>\n"));
    }
    if long {
        html.push_str("<meta name=timeout content=long>\n");
    }
    // As wptserve generates it.
    if rel.ends_with(".any.js") {
        html.push_str("<script>\nself.GLOBAL = { isWindow: function() { return true; }, isWorker: function() { return false; }, isShadowRealm: function() { return false; } };\n</script>\n");
    }
    html.push_str("<script src=\"/resources/testharness.js\"></script>\n");
    html.push_str("<script src=\"/resources/testharnessreport.js\"></script>\n");
    for s in scripts {
        html.push_str(&format!("<script src=\"{s}\"></script>\n"));
    }
    html.push_str("<div id=log></div>\n");
    html.push_str(&format!("<script src=\"{file}\"></script>\n"));
    Some(html)
}

/// The globals an `.any.js` test runs in (`// META: global=`; the default
/// is window and dedicated worker).
fn any_globals(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = false;
    for line in source.lines() {
        let Some(meta) = line.trim().strip_prefix("// META:") else {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            break;
        };
        if let Some(g) = meta.trim().strip_prefix("global=") {
            seen = true;
            for g in g.split(',').map(str::trim) {
                match g {
                    "worker" => out.extend(
                        ["dedicatedworker", "sharedworker", "serviceworker"].map(String::from),
                    ),
                    "default" => out.extend(["window", "dedicatedworker"].map(String::from)),
                    g => out.push(g.to_owned()),
                }
            }
        }
    }
    if !seen {
        out.extend(["window", "dedicatedworker"].map(String::from));
    }
    out
}

/// The worker test pages of an `.any.js` or `.worker.js` test file.
fn worker_jobs(dir: &str, name: &str, source: &str) -> Vec<(String, String)> {
    let page = |worker: &str, title: Option<&str>| {
        let mut html = String::from("<!doctype html>\n<meta charset=utf-8>\n");
        if let Some(t) = title {
            html.push_str(&format!("<title>{t}</title>\n"));
        }
        html.push_str("<script src=\"/resources/testharness.js\"></script>\n");
        html.push_str("<script src=\"/resources/testharnessreport.js\"></script>\n");
        html.push_str("<div id=log></div>\n");
        html.push_str(&format!(
            "<script>\nfetch_tests_from_worker({worker});\n</script>\n"
        ));
        html
    };
    let title = source
        .lines()
        .find_map(|l| l.trim().strip_prefix("// META: title=").map(str::trim));
    // Each variant is its own test page; its worker script gets the
    // variant's query too (as wptserve generates it).
    let variants = js_variants(source);
    let variants = if variants.is_empty() {
        vec![String::new()]
    } else {
        variants
    };
    let mut out = Vec::new();
    if let Some(base) = name.strip_suffix(".worker.js") {
        if base.ends_with(".any") {
            return Vec::new();
        }
        for v in &variants {
            let worker = format!("new Worker(\"{name}{v}\")");
            out.push((format!("{dir}/{base}.worker.html{v}"), page(&worker, title)));
        }
        return out;
    }
    let Some(base) = name.strip_suffix(".any.js") else {
        return Vec::new();
    };
    for v in &variants {
        out.extend(any_worker_jobs(dir, base, source, v, title, &page));
    }
    out
}

/// The worker pages of variant `v` of `<base>.any.js`.
fn any_worker_jobs(
    dir: &str,
    base: &str,
    source: &str,
    v: &str,
    title: Option<&str>,
    page: &dyn Fn(&str, Option<&str>) -> String,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let script = format!("{base}.any.worker.js{v}");
    for g in any_globals(source) {
        match g.as_str() {
            "dedicatedworker" => out.push((
                format!("{dir}/{base}.any.worker.html{v}"),
                page(&format!("new Worker(\"{script}\")"), title),
            )),
            "sharedworker" => out.push((
                format!("{dir}/{base}.any.sharedworker.html{v}"),
                page(&format!("new SharedWorker(\"{script}\")"), title),
            )),
            // As wptserve generates it: register the script as a service
            // worker (out of the way of other tests) and fetch its tests.
            "serviceworker" => {
                let register = format!(
                    r#"(async function() {{
  const scope = 'does/not/exist';
  let reg = await navigator.serviceWorker.getRegistration(scope);
  if (reg) await reg.unregister();
  reg = await navigator.serviceWorker.register("{script}", {{scope}});
  fetch_tests_from_worker(reg.installing);
}})();"#
                );
                let html = page("null", title).replace("fetch_tests_from_worker(null);", &register);
                out.push((format!("{dir}/{base}.any.serviceworker.html{v}"), html));
            }
            _ => {}
        }
    }
    out
}

/// wptserve's generated worker script for `<base>.any.worker.js`.
pub(crate) fn any_worker_script(root: &Path, url_path: &str) -> Option<String> {
    let test_path = url_path.strip_suffix(".any.worker.js")?.to_owned() + ".any.js";
    let file = root.join(test_path.trim_start_matches('/'));
    let source = std::fs::read_to_string(file).ok()?;
    let mut out = String::from(
        "self.GLOBAL = { isWindow: function() { return false; }, isWorker: function() { return true; }, isShadowRealm: function() { return false; } };\n",
    );
    out.push_str("importScripts(\"/resources/testharness.js\");\n");
    for line in source.lines() {
        let Some(meta) = line.trim().strip_prefix("// META:") else {
            if line.trim().is_empty() || line.trim_start().starts_with("//") {
                continue;
            }
            break;
        };
        if let Some(s) = meta.trim().strip_prefix("script=") {
            out.push_str(&format!("importScripts({:?});\n", s.trim()));
        }
    }
    out.push_str(&format!("importScripts({test_path:?});\ndone();\n"));
    Some(out)
}

/// Serves the checkout to worker threads (scripts, `importScripts()`,
/// module imports, `fetch()`/XHR), like `WptHost` does for the page.
#[derive(Debug)]
struct WptWorkerEnv {
    root: PathBuf,
    /// The test's profile, shared by the page and its workers (events are
    /// routed to the runtime that made the request).
    storage: Option<std::sync::Arc<StorageRouter>>,
    /// Media jobs of the workers (WebCodecs codecs), in process.
    jobs: std::sync::Arc<crate::wpt_serve::WptJobs>,
}

impl rustomium_bindings::workers::WorkerEnvironment for WptWorkerEnv {
    fn media_jobs(&self) -> Option<std::sync::Arc<dyn rustomium_bindings::mediajobs::MediaJobs>> {
        let jobs: std::sync::Arc<dyn rustomium_bindings::mediajobs::MediaJobs> = self.jobs.clone();
        Some(jobs)
    }

    fn fetch_script(
        &self,
        request: &rustomium_bindings::workers::ScriptRequest,
    ) -> Result<rustomium_bindings::workers::ScriptResponse, String> {
        use rustomium_bindings::workers::ScriptDestination;
        // As the renderer: main scripts are same-origin requests, module
        // imports use CORS and `importScripts()` is no-cors.
        let mode = match request.destination {
            ScriptDestination::Script if !request.module => "no-cors",
            ScriptDestination::Script
            | ScriptDestination::Json
            | ScriptDestination::Text
            | ScriptDestination::AudioWorklet => "cors",
            _ => "same-origin",
        };
        let mut headers = Vec::new();
        if request.destination == ScriptDestination::ServiceWorker {
            headers.push(("service-worker".to_owned(), "script".to_owned()));
        }
        let served = crate::wpt_serve::worker_script(
            &self.root,
            &request.origin,
            &rustomium_script::NetRequest {
                method: "GET".into(),
                url: request.url.clone(),
                mode: mode.into(),
                credentials: request.credentials.clone(),
                headers,
                csp: request.csp.clone(),
                ..Default::default()
            },
        )?;
        let content_type = served
            .content_type()
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        Ok(rustomium_bindings::workers::ScriptResponse {
            service_worker_allowed: served.header("service-worker-allowed").map(str::to_owned),
            policies: policies_of(&served),
            body: String::from_utf8_lossy(&served.body).into_owned(),
            url: served.url,
            content_type,
        })
    }

    fn net(
        &self,
        client_url: &str,
        request: rustomium_script::NetRequest,
    ) -> Result<rustomium_script::NetResponse, String> {
        crate::wpt_serve::as_result(crate::wpt_serve::respond(&self.root, client_url, &request))
    }

    fn websocket_connect(
        &self,
        request: rustomium_bindings::websocket::SocketRequest,
        sink: rustomium_bindings::websocket::SocketSink,
    ) -> Result<Box<dyn rustomium_bindings::websocket::SocketHandle>, String> {
        crate::wpt_socket::connect(&request, sink)
    }

    fn storage(&self) -> Option<std::rc::Rc<dyn rustomium_storage::StorageBackend>> {
        let router = self.storage.as_ref()?;
        let waker = rustomium_bindings::workers::current_thread_waker()
            .unwrap_or_else(|| std::sync::Arc::new(|| {}));
        Some(std::rc::Rc::new(router.consumer(waker)))
    }
}

/// Collects the tests of every test directory, reading the directories on
/// all cores (tens of thousands of files: the reads dominate).
fn collect(
    root: &Path,
    opts: &Options,
    jobs: &mut Vec<Job>,
    skipped: &mut usize,
) -> Result<(), String> {
    let dirs = test_dirs(root)?;
    let next = std::sync::atomic::AtomicUsize::new(0);
    type DirJobs = Result<(Vec<Job>, usize), String>;
    let found: Mutex<Vec<Option<DirJobs>>> = Mutex::new((0..dirs.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..crate::pool::worker_count() {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(dir) = dirs.get(i) else { break };
                    let r = collect_dir(root, dir, opts);
                    if let Ok(mut f) = found.lock() {
                        f[i] = Some(r);
                    }
                }
            });
        }
    });
    for r in found.into_inner().unwrap_or_default().into_iter().flatten() {
        let (mut j, n) = r?;
        jobs.append(&mut j);
        *skipped += n;
    }
    Ok(())
}

/// The tests of one directory (not recursive) and the number of skipped
/// XML files without testharness.js.
fn collect_dir(root: &Path, dir: &str, opts: &Options) -> Result<(Vec<Job>, usize), String> {
    let mut jobs = Vec::new();
    let mut skipped = 0;
    {
        let full = root.join(dir);
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&full)
            .map_err(|e| format!("cannot read {}: {e}", full.display()))?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = format!("{dir}/{name}");
            if worker_variants(dir) && (name.ends_with(".any.js") || name.ends_with(".worker.js")) {
                let src =
                    String::from_utf8_lossy(&std::fs::read(&path).map_err(|e| e.to_string())?)
                        .into_owned();
                for (id, html) in worker_jobs(dir, &name, &src) {
                    if opts.matches(&id) {
                        jobs.push(Job { id, html });
                    }
                }
                if name.ends_with(".worker.js") {
                    continue;
                }
            }
            let (id, html, variants) = if name.ends_with(".any.js") || name.ends_with(".window.js")
            {
                let id = if let Some(base) = name.strip_suffix(".any.js") {
                    format!("{dir}/{base}.any.html")
                } else {
                    format!("{dir}/{}.html", name.trim_end_matches(".js"))
                };
                if !opts.matches(&id) {
                    continue;
                }
                let src =
                    String::from_utf8_lossy(&std::fs::read(&path).map_err(|e| e.to_string())?)
                        .into_owned();
                match wrapper_for_js(&rel, &src) {
                    Some(h) => (id, h, js_variants(&src)),
                    None => continue,
                }
            } else if name.ends_with(".html") || name.ends_with(".htm") {
                if !opts.matches(&rel) || name.contains("-manual") {
                    continue;
                }
                let (html, _) = decode_html(&std::fs::read(&path).map_err(|e| e.to_string())?);
                if !has_testharness(&html) {
                    continue;
                }
                let variants = html_variants(&html);
                (rel, html, variants)
            } else if name.ends_with(".xhtml")
                || name.ends_with(".xht")
                || name.ends_with(".xml")
                || name.ends_with(".svg")
            {
                if !opts.matches(&rel) {
                    continue;
                }
                let src =
                    String::from_utf8_lossy(&std::fs::read(&path).map_err(|e| e.to_string())?)
                        .into_owned();
                if !src.contains("testharness.js") {
                    skipped += 1;
                    continue;
                }
                let variants = html_variants(&src);
                (rel, src, variants)
            } else {
                continue;
            };
            // Each variant is a test of its own (`<path>?<variant>`).
            for id in variant_ids(&id, &variants) {
                if opts.matches(&id) {
                    jobs.push(Job {
                        id,
                        html: html.clone(),
                    });
                }
            }
        }
    }
    Ok((jobs, skipped))
}

/// Whether a page loads the harness (its text may just tell of it).
fn has_testharness(html: &str) -> bool {
    html.match_indices("testharness.js").any(|(at, _)| {
        let before = &html[..at];
        let tag = before.rfind('<').map(|i| &before[i + 1..]);
        tag.is_some_and(|t| t.get(..6).is_some_and(|n| n.eq_ignore_ascii_case("script")))
    })
}

/// The subtest results of one test file (by job index).
type FileResults = (usize, Vec<(String, Outcome)>);

fn status_name(s: i64) -> &'static str {
    match s {
        0 => "PASS",
        1 => "FAIL",
        2 => "TIMEOUT",
        3 => "NOTRUN",
        4 => "PRECONDITION_FAILED",
        _ => "?",
    }
}

fn run_test(root: &Path, job: &Job) -> Vec<(String, Outcome)> {
    let path = job.path();
    let origin = if path.contains(".https.") || path.ends_with(".serviceworker.html") {
        HTTPS_ORIGIN
    } else {
        ORIGIN
    };
    rustomium_bindings::canvas::set_image_decoder(
        rustomium_renderer::image_decode::decode_for_script,
    );
    let page_url = format!("{origin}/{}", job.id);
    let view = std::rc::Rc::new(crate::wpt_serve::WptView::new(root, &page_url));
    view.preload_font_faces(&job.html);
    let view_host: std::rc::Rc<dyn rustomium_script::ViewHost> = view.clone();
    let agent = AgentSlot::default();
    let mut page = Page::new(PageOptions {
        url: format!("{origin}/{}", job.id),
        scripting: true,
        host: Box::new(WptHost {
            root: root.to_path_buf(),
            url: page_url.clone(),
            agent: agent.clone(),
            missing: Default::default(),
        }),
        console_to_stderr: std::env::var_os("WPT_LOG").is_some(),
        view: Some(view_host),
    });
    let _ = agent.set(page.agent().clone());
    page.use_real_time_timers();
    view.set_env(page.env());
    crate::wpt_serve::reset_cookies();
    let served = crate::wpt_serve::page_headers(root, &page_url);
    crate::wpt_timing::replaced(&page_url, job.html.len());
    if let Some(mut timing) = crate::wpt_timing::take() {
        timing.content_type = "text/html".into();
        // (The navigation started before the request.)
        timing.start /= 2;
        page.set_navigation(&rustomium_bindings::loadtiming::Navigation {
            timing: (*timing).clone(),
            ..Default::default()
        });
        page.navigation_ended(&timing);
    }
    if !served.headers.is_empty() {
        let document = page.with_dom(|_, d| d);
        rustomium_bindings::policies::set_policies(
            page.env(),
            Some(document),
            policies_of(&served),
        );
        page.with_vm(rustomium_bindings::csp::sandbox_page);
    }
    // `test_driver.get_computed_role/label` (see `wpt_serve::serve`).
    if std::env::var_os("WPT_NO_AX").is_none() {
        page.with_vm(rustomium_bindings::accessibility::install_test_hooks);
    }
    // `<meta name=timeout content=long>` (WPT's long timeout: 6x).
    let long = is_long(&job.html);
    page.set_step_limit(Some(if long { STEP_BUDGET * 6 } else { STEP_BUDGET }));
    // The wall-clock limit scales with the step budget, or long tests that
    // are slow but finite run out of time before their steps.
    let limit = if long {
        file_timeout() * 6
    } else {
        file_timeout()
    };
    let started = std::time::Instant::now();
    let _watchdog = watchdog(page.interrupt_handle(), limit);
    // Worker threads load from the checkout too; bound the real time the
    // page waits for busy workers (tests that leave a worker spinning).
    // A fresh temporary profile per test file (deleted when dropped).
    let profile = rustomium_storage::LocalBackend::temporary().ok().map(|b| {
        let b: std::sync::Arc<dyn rustomium_storage::StorageBackend + Send + Sync> =
            std::sync::Arc::new(b);
        StorageRouter::new(b)
    });
    page.set_worker_environment(Some(std::sync::Arc::new(WptWorkerEnv {
        root: root.to_path_buf(),
        storage: profile.clone(),
        jobs: std::sync::Arc::new(crate::wpt_serve::WptJobs::new(std::sync::Arc::default())),
    })));
    page.set_agent_wait_limit(std::time::Duration::from_secs(30));
    let storage = profile.map(|r| {
        let b: std::rc::Rc<dyn rustomium_storage::StorageBackend> =
            std::rc::Rc::new(r.consumer(std::sync::Arc::new(|| {})));
        b
    });
    rustomium_bindings::storage::set_backend(page.env(), storage);
    let ct = if path.ends_with(".svg") {
        Some("image/svg+xml")
    } else if path.ends_with(".xml") {
        Some("application/xml")
    } else if path.ends_with(".xhtml") || path.ends_with(".xht") {
        Some("application/xhtml+xml")
    } else {
        None
    };
    // (A `charset` of the headers goes before the page's own.)
    let named = charset_of(&served);
    let reread = named.and_then(|e| Some((e, std::fs::read(root.join(path)).ok()?)));
    let decoded = reread.map(|(e, bytes)| e.decode(&bytes).0.into_owned());
    let source = decoded.as_ref().unwrap_or(&job.html);
    let html = if path.contains(".sub.") {
        substitute(source, &page_url, Escape::for_path(path))
    } else {
        source.clone()
    };
    // The screen (`device-*` media features) is the same for the page and
    // its frames: the top-level viewport, which is also what `screen`
    // reports to scripts when the embedder tells no screen.
    rustomium_style::media::set_screen_size(Some((800.0, 600.0)));
    // `load` waits for the images found once parsing is done.
    page.set_load_delayed(true);
    // A test in a legacy encoding (decoded with it when collected).
    if let Some(encoding) = named {
        page.set_encoding(encoding.name());
    } else if ct.is_none()
        && let (_, Some(encoding)) = decode_html(html.as_bytes())
    {
        page.set_encoding(encoding);
    }
    match ct {
        Some(ct) => page.load_xml(&html, ct, page.time()),
        None => {
            page.feed(&html);
            page.finish();
        }
    }
    // `--verify-style`: incremental restyles after each round of the event
    // loop are checked against full ones (see `crate::stylecheck`).
    let mut stylist = rustomium_style::Stylist::new();
    let mut checker = crate::stylecheck::enabled().then(|| {
        crate::stylecheck::StyleChecker::new(
            &mut stylist,
            rustomium_style::computed::Device {
                viewport_width: 800.0,
                viewport_height: 600.0,
                device_pixel_ratio: 1.0,
                color_scheme: rustomium_style::computed::ColorScheme::Light,
            },
        )
    });
    let mut check = |page: &Page| {
        if let Some(c) = checker.as_mut() {
            page.with_dom(|dom, document| {
                c.check(dom, document);
            });
        }
    };
    check(&page);
    let console = drive(&mut page, &view, 120_000.0, &mut check);
    if let Some(c) = &checker {
        crate::stylecheck::record(&job.id, c, 0, Vec::new());
    }
    rustomium_bindings::storage::set_backend(page.env(), None);
    let results = console
        .iter()
        .find_map(|m| m.text.strip_prefix("__WPT_RESULTS__"))
        .and_then(|j| serde_json::from_str::<Value>(j).ok());
    let Some(results) = results else {
        let why = if page.is_halted() && started.elapsed() >= limit {
            format!(
                "wall-clock limit of {}s exceeded (timeout)",
                limit.as_secs()
            )
        } else if page.is_halted() {
            "step budget exhausted (timeout)".to_owned()
        } else {
            let errors = page.env().state.borrow().reported_errors.join("; ");
            format!("no results (harness did not complete); errors: {errors}")
        };
        return vec![(job.id.clone(), Outcome::Fail(why))];
    };
    let mut out = Vec::new();
    if let Some(tests) = results["tests"].as_array() {
        for t in tests {
            let name = t[0].as_str().unwrap_or("");
            let status = t[1].as_i64().unwrap_or(1);
            let id = format!("{}#{}", job.id, printable(name));
            let outcome = if status == 0 {
                Outcome::Pass
            } else {
                Outcome::Fail(format!(
                    "{}: {}",
                    status_name(status),
                    t[2].as_str().unwrap_or("")
                ))
            };
            out.push((id, outcome));
        }
    }
    let harness = results["status"].as_i64().unwrap_or(0);
    if harness != 0 || out.is_empty() {
        out.push((
            job.id.clone(),
            Outcome::Fail(format!(
                "harness status {harness}: {}",
                results["message"].as_str().unwrap_or("")
            )),
        ));
    }
    out
}

/// The WPT checkout: `tests/third_party/wpt`, or `WPT_ROOT` (another
/// checkout of the same revision, e.g. a sparse one with more paths).
fn wpt_root() -> Result<PathBuf, String> {
    match std::env::var_os("WPT_ROOT") {
        Some(r) => Ok(PathBuf::from(r)),
        None => suites::require(&WPT),
    }
}

/// A subtest's name on one line, as ids hold it: its control characters
/// are spelled out (tools that normalize line ends would otherwise split
/// the line of a name with a carriage return in the expectations).
fn printable(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '\n' => out.push(' '),
            '\t' => out.push(c),
            c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// Whether a test asks for WPT's long timeout (6x).
fn is_long(html: &str) -> bool {
    let h = html.to_ascii_lowercase();
    h.contains("name=timeout content=long")
        || h.contains("name=\"timeout\" content=\"long\"")
        || h.contains("name='timeout' content='long'")
}

/// The worker process side of [`run_jobs`] (`xtask wpt --worker`).
fn worker() -> ExitCode {
    let root = match wpt_root() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let trace = std::env::var_os("WPT_TRACE_JOBS").is_some();
    crate::pool::serve(
        move |job| {
            let job = Job {
                id: job["id"].as_str().unwrap_or("").to_owned(),
                html: job["html"].as_str().unwrap_or("").to_owned(),
            };
            let started = std::time::Instant::now();
            if trace {
                eprintln!("start {}", job.id);
            }
            let r = run_test(&root, &job);
            if trace {
                eprintln!("end {} {:?}", job.id, started.elapsed());
            }
            let list: Vec<Value> = r
                .iter()
                .map(|(id, o)| serde_json::json!([id, report::outcome_to_json(o)]))
                .collect();
            (Value::Array(list), false)
        },
        |job, panic| {
            let id = job["id"].as_str().unwrap_or("");
            serde_json::json!([[id, ["crash", format!("panic: {panic}")]]])
        },
    )
}

/// Runs `jobs` (indices into `all`) in `workers` worker processes (crash
/// and hang isolation, see [`crate::pool`]); results by index into `all`.
fn run_jobs(all: &[Job], jobs: &[usize], workers: usize) -> Vec<FileResults> {
    let payloads: Vec<Value> = jobs
        .iter()
        .map(|&i| serde_json::json!({ "id": all[i].id, "html": all[i].html }))
        .collect();
    let args = vec!["wpt".to_owned(), "--worker".to_owned()];
    // The in-process limits (step budget, wall clock) end a test well
    // before this; only a hang in native code reaches it.
    let deadline = |k: usize| {
        let limit = if is_long(&all[jobs[k]].html) {
            file_timeout() * 6
        } else {
            file_timeout()
        };
        limit + std::time::Duration::from_secs(90)
    };
    let label = |k: usize| all[jobs[k]].id.clone();
    let results = crate::pool::run(&args, &payloads, workers, 1, &deadline, &label);
    results
        .into_iter()
        .enumerate()
        .map(|(k, r)| {
            let id = &all[jobs[k]].id;
            let list = match r {
                crate::pool::JobResult::Done(v) => v
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|e| {
                                (
                                    e[0].as_str().unwrap_or("").to_owned(),
                                    report::outcome_from_json(&e[1]),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                crate::pool::JobResult::Died(m) => vec![(id.clone(), Outcome::Crash(m))],
                crate::pool::JobResult::Killed(m) => vec![(id.clone(), Outcome::Fail(m))],
            };
            (jobs[k], list)
        })
        .collect()
}

/// `--verify-style` runs in process (the style checker's records are
/// process-global), without crash isolation.
fn run_in_process(root: &Path, jobs: &[Job]) -> Vec<FileResults> {
    let results: Mutex<Vec<FileResults>> = Mutex::new(Vec::new());
    let crashes = report::run_parallel(jobs, |job| {
        let r = run_test(root, job);
        let i = jobs
            .iter()
            .position(|j| std::ptr::eq(j, job))
            .unwrap_or(usize::MAX);
        if let Ok(mut v) = results.lock() {
            v.push((i, r));
        }
        Outcome::Pass
    });
    let mut results = results.into_inner().unwrap_or_default();
    for (i, c) in crashes.into_iter().enumerate() {
        if let Outcome::Crash(m) = c {
            results.push((i, vec![(jobs[i].id.clone(), Outcome::Crash(m))]));
        }
    }
    results
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--worker") {
        return worker();
    }
    let opts = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    if opts.verify_style {
        crate::stylecheck::enable();
    }
    let root = match wpt_root() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let started = std::time::Instant::now();
    let mut jobs = Vec::new();
    let mut skipped = 0;
    if let Err(e) = collect(&root, &opts, &mut jobs, &mut skipped) {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "xtask: collected {} WPT test files ({skipped} non-testharness XML files skipped) in {:.1}s",
        jobs.len(),
        started.elapsed().as_secs_f64()
    );
    let mut results = if opts.verify_style {
        run_in_process(&root, &jobs)
    } else {
        let all: Vec<usize> = (0..jobs.len()).collect();
        run_jobs(&jobs, &all, crate::pool::worker_count())
    };
    results.sort_by_key(|(i, _)| *i);
    let run = report::Run {
        name: "wpt",
        command: "cargo xtask wpt",
        sources: &[&WPT],
    };
    // `WPT_NO_RETRY=1`: no one-at-a-time retries (a new directory whose
    // failures have no expectations yet would retry every file).
    if !opts.verify_style && std::env::var_os("WPT_NO_RETRY").is_none() {
        retry_regressions(&run, &jobs, &mut results);
    }
    let seconds = started.elapsed().as_secs_f64();
    eprintln!("xtask: wpt finished in {seconds:.1}s");
    let mut ids = Vec::new();
    let mut outcomes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut duplicates = 0usize;
    for (_, r) in results {
        for (id, o) in r {
            // Duplicate subtest names get a counter.
            let mut unique = id.clone();
            let mut n = 1;
            while !seen.insert(unique.clone()) {
                n += 1;
                unique = format!("{id} ({n})");
            }
            if n > 1 {
                duplicates += 1;
            }
            ids.push(unique);
            outcomes.push(o);
        }
    }
    // Many duplicate names usually mean a test re-ran itself (e.g. scripts
    // executing twice), which inflates the counts; make that visible.
    if duplicates > 0 {
        eprintln!(
            "xtask: warning: {duplicates} subtests had duplicate names (each counted separately with a \" (n)\" suffix)"
        );
    }
    let crashed = report::write_crashes("wpt", &ids, &outcomes);
    let mut extra = report::area_report("wpt", &ids, &outcomes);
    extra["files"] = jobs.len().into();
    extra["crashed_tests"] = crashed.into();
    extra["seconds"] = seconds.round().into();
    let code = report::finish_with(&run, &ids, &outcomes, &opts, extra);
    if opts.verify_style && crate::stylecheck::summarize("wpt") > 0 {
        return ExitCode::FAILURE;
    }
    code
}

/// Re-runs each test file with a regression once more, alone (no parallel
/// load), and keeps the retry's results if they have no regression: a file
/// counts as regressed only if it fails twice. Timing-sensitive tests
/// (workers, virtual time racing real threads) can fail under the load of
/// a parallel run without being broken.
fn retry_regressions(run: &report::Run<'_>, jobs: &[Job], results: &mut [FileResults]) {
    const MAX_RETRIES: usize = 200;
    let Ok(expected) = report::load_expectations(run) else {
        // `report::finish` reports the error.
        return;
    };
    let regressed = |r: &[(String, Outcome)]| {
        r.iter()
            .any(|(id, o)| !matches!(o, Outcome::Pass) && expected.expects_pass(id))
    };
    let to_retry: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, (i, r))| *i < jobs.len() && regressed(r))
        .map(|(k, _)| k)
        .collect();
    if to_retry.is_empty() {
        return;
    }
    // Retries run one at a time; thousands of "regressions" mean the
    // expectations do not describe this set of tests (e.g. newly added
    // directories), not flakiness.
    if to_retry.len() > MAX_RETRIES {
        eprintln!(
            "xtask: {} test files have regressions; not retrying more than {MAX_RETRIES} (expectations out of date?)",
            to_retry.len()
        );
        return;
    }
    eprintln!(
        "xtask: retrying {} test file(s) with regressions, one at a time",
        to_retry.len()
    );
    for &k in &to_retry {
        eprintln!("xtask: retry  pending       {}", jobs[results[k].0].id);
    }
    let (mut recovered, mut still) = (0usize, 0usize);
    let indices: Vec<usize> = to_retry.iter().map(|&k| results[k].0).collect();
    // One worker: the files run one at a time.
    let retries = run_jobs(jobs, &indices, 1);
    for (k, (_, retry)) in to_retry.into_iter().zip(retries) {
        let job = &jobs[results[k].0];
        if regressed(&retry) {
            still += 1;
            eprintln!("xtask: retry  FAILED again  {}", job.id);
        } else {
            recovered += 1;
            eprintln!("xtask: retry  recovered     {} (flaky under load)", job.id);
            results[k].1 = retry;
        }
    }
    eprintln!("xtask: retries: {recovered} recovered, {still} still failing");
}

/// Virtual time between animation frames, in ms.
const FRAME_MS: f64 = 16.0;

/// Runs a loaded page's event loop on virtual time (as
/// [`Page::run_virtual`] does), delivering the view host's network
/// responses and image events whenever the page is idle; the window `load`
/// event is released after the first round (the images found at parse
/// time have loaded by then). Running CSS animations and transitions get
/// animation frames (every 16 ms of virtual time), as do
/// `requestAnimationFrame` callbacks and due intersection and resize
/// observations, while nothing else is due (until the harness reported
/// its results). `after_round` runs after
/// each round. Returns the console messages.
pub(crate) fn drive(
    page: &mut Page,
    view: &crate::wpt_serve::WptView,
    max_ms: f64,
    after_round: &mut dyn FnMut(&Page),
) -> Vec<rustomium_bindings::ConsoleMessage> {
    let mut released = false;
    // Animation frames run on a 16 ms grid from the last one (a vsync
    // clock): timers due all the time (`setInterval(f)`) do not hold
    // them back.
    let mut last_frame: Option<f64> = None;
    // When the last animation frame ran, in real time: while tasks keep
    // coming (or the clock waits for the network), frames still come
    // every 16 ms of real time, as a browser's rendering opportunities do
    // (a page polling `getStats()` in a loop still captures its canvas).
    let mut last_frame_real = std::time::Instant::now();
    // When the loop started waiting (real time, and the clock then).
    let mut waiting_since: Option<(std::time::Instant, f64)> = None;
    let mut console = Vec::new();
    loop {
        let now = page.time();
        page.run_virtual(now);
        if page.is_halted() {
            console.extend(page.take_console());
            return console;
        }
        after_round(page);
        view.tick_animations(page);
        // `test_driver` input waits for the tasks before it.
        let delivered = view.pump(page) || crate::wpt_input::pump(page, view);
        if !released {
            released = true;
            page.set_load_delayed(false);
            continue;
        }
        let busy = delivered || view.waiting();
        if busy
            && !(last_frame.is_none() && view.render_blocked())
            && page.has_animation_frame_callbacks()
            && last_frame_real.elapsed() >= std::time::Duration::from_secs_f64(FRAME_MS / 1000.0)
            && {
                console.extend(page.take_console());
                !console
                    .iter()
                    .any(|m| m.text.starts_with("__WPT_RESULTS__"))
            }
        {
            let f = next_frame(last_frame, now);
            if f <= max_ms {
                last_frame = Some(f);
                last_frame_real = std::time::Instant::now();
                page.run_animation_frame(f);
                view.tick_animations(page);
                page.update_resize_observations();
                page.update_intersection_observations();
                page.update_timeline();
                continue;
            }
        }
        if delivered {
            continue;
        }
        // A service worker is answering a request (on its thread), or
        // WebRTC traffic is flowing: the clock keeps to real time, so timers
        // still fire while media streams without a pause.
        if view.waiting() {
            let (since, from) = *waiting_since.get_or_insert((std::time::Instant::now(), now));
            std::thread::sleep(std::time::Duration::from_millis(1));
            let caught_up = (from + since.elapsed().as_secs_f64() * 1000.0).min(max_ms);
            if let Some(t) = page
                .next_timer_due()
                .into_iter()
                .chain(view.next_held())
                .reduce(f64::min)
                .filter(|t| *t <= caught_up && !view.waiting_for_worker())
            {
                page.set_time(t.max(now));
                waiting_since = None;
            }
            continue;
        }
        waiting_since = None;
        // The performance timeline measures what the page paints now (a
        // document waiting for its first contentful paint changed, input
        // events wait for the frame that ends them).
        if page.timeline_due() {
            page.update_timeline();
            continue;
        }
        // The next animation frame: `requestAnimationFrame` callbacks and
        // running animations get one every 16 ms.
        let frame = if page.has_animation_frame_callbacks() || page.observations_due() {
            Some(next_frame(last_frame, now))
        } else {
            view.animation_deadline()
                .filter(|t| t.is_finite())
                .map(|t| t.max(next_frame(last_frame, now)))
        };
        let timer = match (page.next_timer_due(), view.next_held()) {
            (Some(t), Some(h)) => Some(t.min(h)),
            (t, h) => t.or(h),
        };
        // Animation frames are only run until the harness reported (pages
        // that animate forever would otherwise run to `max_ms`).
        console.extend(page.take_console());
        let reported = console
            .iter()
            .any(|m| m.text.starts_with("__WPT_RESULTS__"));
        let frame = frame.filter(|_| !reported);
        // Audio streams between real-time contexts: the page polls them
        // with timers, so the clock keeps to real time until the harness
        // reported.
        if !reported && rustomium_bindings::webaudio::streaming(page.env()) {
            let next = match (timer, frame) {
                (Some(t), Some(f)) => Some(t.min(f)),
                (t, f) => t.or(f),
            };
            if let Some(next) = next.filter(|n| *n > now && *n <= max_ms) {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    ((next - now) / 1000.0).min(0.2),
                ));
            }
        }
        // A recording's data comes on its own, on real time: the clock
        // keeps to it (in 10 ms steps) until the harness reported.
        if !reported && rustomium_bindings::mediajobs::active(page.env()) {
            const STEP: f64 = 10.0;
            let next = match (timer, frame) {
                (Some(t), Some(f)) => Some(t.min(f)),
                (t, f) => t.or(f),
            };
            // (Animation frames come every 16 ms anyway.)
            if frame.is_none() && next.is_none_or(|n| n > now + STEP) && now + STEP <= max_ms {
                std::thread::sleep(std::time::Duration::from_secs_f64(STEP / 1000.0));
                page.set_time(now + STEP);
                continue;
            }
            if let Some(n) = next.filter(|n| *n > now) {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    ((n - now) / 1000.0).min(0.2),
                ));
            }
        }
        match (timer, frame) {
            (Some(t), f) if t <= max_ms && f.is_none_or(|f| t < f) => page.set_time(t.max(now)),
            (_, Some(f)) if f <= max_ms => {
                last_frame = Some(f);
                last_frame_real = std::time::Instant::now();
                page.run_animation_frame(f);
                view.tick_animations(page);
                // "Update the rendering": resize observations after style
                // and layout, then intersection observations.
                page.update_resize_observations();
                page.update_intersection_observations();
                page.update_timeline();
            }
            _ => {
                console.extend(page.take_console());
                return console;
            }
        }
    }
}

/// The first tick of the 16 ms frame grid that started at `last` (the
/// last animation frame) after `now`.
fn next_frame(last: Option<f64>, now: f64) -> f64 {
    match last {
        Some(l) if l + FRAME_MS > now => l + FRAME_MS,
        Some(l) => now + FRAME_MS - (now - l) % FRAME_MS,
        None => now + FRAME_MS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_variants_are_found() {
        let html = r##"<!doctype html>
<meta charset=utf-8>
<meta name="variant" content="?1-1000">
<META content='?1001-last' NAME=variant>
<meta name=variant content=?class=vrl,text>
<meta name="variant" content="?1-1000">
<meta name="viewport" content="width=device-width">
<meta name="variant" content="#frag">
<meta name="variant" content="?a=1&amp;b=2">"##;
        assert_eq!(
            html_variants(html),
            ["?1-1000", "?1001-last", "?class=vrl,text", "?a=1&b=2"]
        );
        assert!(html_variants("<meta name=timeout content=long>").is_empty());
    }

    #[test]
    fn variant_ids_keep_plain_ids() {
        assert_eq!(variant_ids("a/b.html", &[]), ["a/b.html"]);
        let v = vec!["?x".to_owned(), String::new()];
        assert_eq!(variant_ids("a/b.html", &v), ["a/b.html?x", "a/b.html"]);
        let job = Job {
            id: "a/b.https.html?x=1".into(),
            html: String::new(),
        };
        assert_eq!(job.path(), "a/b.https.html");
    }

    #[test]
    fn subtest_names_are_one_line() {
        assert_eq!(printable("a\nb\tc é"), "a b\tc é");
        assert_eq!(printable("vnd\r.api\0+\x7f"), "vnd\\x0d.api\\x00+\\x7f");
    }

    #[test]
    fn js_variants_and_worker_pages() {
        let src = "// META: global=window,dedicatedworker\n// META: variant=?1-10\n// META: variant=?11-last\ntest(() => {});\n";
        assert_eq!(js_variants(src), ["?1-10", "?11-last"]);
        let jobs = worker_jobs("d", "t.any.js", src);
        let ids: Vec<&str> = jobs.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            ["d/t.any.worker.html?1-10", "d/t.any.worker.html?11-last"]
        );
        assert!(jobs[0].1.contains("new Worker(\"t.any.worker.js?1-10\")"));
        let plain = worker_jobs("d", "t.any.js", "test(() => {});\n");
        assert_eq!(plain[0].0, "d/t.any.worker.html");
    }
}
