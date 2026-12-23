//! External conformance suites, pinned to exact commits, and fetching them.
//!
//! Suites are checked out (shallow) into `tests/third_party/<name>`, which is
//! git-ignored. To update a suite, change its `revision` here and re-run
//! `cargo xtask fetch`, then refresh expectations.

use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
pub(crate) struct Suite {
    pub(crate) name: &'static str,
    pub(crate) url: &'static str,
    pub(crate) revision: &'static str,
    /// If non-empty, only these paths are checked out (git sparse checkout).
    pub(crate) sparse: &'static [&'static str],
}

pub(crate) const TEST262: Suite = Suite {
    name: "test262",
    url: "https://github.com/tc39/test262.git",
    revision: "2a1ade303f72d3de80565c921d685222405c32ce",
    sparse: &[],
};

/// Tokenizer tests. Tree-construction tests moved to WPT (see [`WPT`]).
pub(crate) const HTML5LIB: Suite = Suite {
    name: "html5lib-tests",
    url: "https://github.com/html5lib/html5lib-tests.git",
    revision: "c5495c539ca8a79c3c5107f5f14010bcff9a35d5",
    sparse: &[],
};

/// web-platform-tests. WPT is very large, so only the parts we run are
/// checked out; extend `sparse` as more of WPT is wired up.
pub(crate) const WPT: Suite = Suite {
    name: "wpt",
    url: "https://github.com/web-platform-tests/wpt.git",
    revision: "6c8a4923cb89464b20a5cac22abbd10e5594285d",
    sparse: &[
        "/html/syntax/parsing/resources/",
        "/url/resources/",
        "/fetch/data-urls/resources/",
        "/resources/",
        "/common/",
        "/dom/",
        "/interfaces/",
        "/custom-elements/",
        "/shadow-dom/",
        "/html/resources/",
        "/html/semantics/forms/",
        // Platform APIs: Web Crypto, frames and messaging, font loading.
        "/WebCryptoAPI/",
        "/html/browsers/windows/",
        "/html/browsers/origin/",
        "/html/infrastructure/safe-passing-of-structured-data/",
        "/webmessaging/",
        // Page Visibility.
        "/page-visibility/",
        // Permissions, notifications, Fullscreen.
        "/permissions/",
        "/notifications/",
        "/fullscreen/",
        // Storage: IndexedDB, Web Storage and the Cache API (window tests).
        "/IndexedDB/",
        "/webstorage/",
        "/service-workers/cache-storage/",
        "/service-workers/service-worker/",
        // Workers (dedicated and shared) and their cross-thread messaging.
        "/workers/",
        // Selection, editing and the top layer.
        "/selection/",
        "/editing/",
        "/html/semantics/popovers/",
        "/html/semantics/interactive-elements/",
        "/html/editing/",
        // All of CSS: testharness tests (`cargo xtask wpt`), reftests
        // (`cargo xtask reftest`) and their support files.
        "/css/",
        // C1 conformance baseline: `html/dom` and Interop focus areas
        // outside `css/` (see `report::INTEROP_AREAS`).
        "/html/dom/",
        "/urlpattern/",
        "/navigation-api/",
        "/scroll-animations/",
        "/html/semantics/scripting-1/the-script-element/json-module/",
        "/html/semantics/scripting-1/the-script-element/css-module/",
        "/fonts/",
        "/images/",
        // SVG reftests (`cargo xtask reftest`, `.svg` documents and HTML
        // with inline SVG) and their support files.
        "/svg/",
        // WebAssembly JS API and Web API (`cargo xtask wpt wasm/`).
        "/wasm/",
        // Canvas 2D (`<canvas>` and OffscreenCanvas).
        "/html/canvas/",
        // IntersectionObserver and ResizeObserver.
        "/intersection-observer/",
        "/resize-observer/",
        // Web Audio.
        "/webaudio/",
        // Accessibility: computed roles and names (`test_driver`).
        "/accname/",
        "/wai-aria/",
        "/html-aam/",
        // WebRTC (`cargo xtask wpt webrtc/`).
        "/webrtc/",
        // Media Capture and Streams (`getUserMedia`, WebRTC v3).
        "/mediacapture-streams/",
        // Screen Capture (`getDisplayMedia`) and Capture Handle.
        "/screen-capture/",
        "/mediacapture-handle/",
        // Server-sent events and the Fetch API (`cargo xtask wpt
        // eventsource/`, `fetch/api/`).
        "/eventsource/",
        "/fetch/api/",
        // Subresource Integrity, `Integrity-Policy` and response signatures.
        "/subresource-integrity/",
        "/reporting/resources/report-helper.js",
        "/reporting/resources/report.py",
        // Content Security Policy (`cargo xtask wpt content-security-policy/`).
        "/content-security-policy/",
        // Web Animations, and the support files (`createDiv`,
        // `waitForNextFrame`, …) of the CSS animations and transitions tests.
        "/web-animations/",
        // Focus and `inert`; UI events (`test_driver` input).
        "/html/interaction/",
        "/inert/",
        "/uievents/",
        // Missing-API batch 1: scheduling, performance timeline, locks,
        // clipboard, touch, media session, wake lock, share/vibration,
        // audio output devices, highlights and custom states.
        "/scheduler/",
        "/performance-timeline/",
        "/paint-timing/",
        "/largest-contentful-paint/",
        "/layout-instability/",
        "/longtask-timing/",
        "/event-timing/",
        "/resource-timing/",
        "/navigation-timing/",
        "/web-locks/",
        "/clipboard-apis/",
        "/touch-events/",
        "/pointerevents/",
        "/mediasession/",
        "/screen-wake-lock/",
        "/web-share/",
        "/vibration/",
        "/audio-output/",
        "/custom-state-pseudo-class/",
        "/css/css-highlight-api/",
        // Missing-API batch 2: gamepad, recording and element capture,
        // WebCodecs, credentials and WebAuthn, the origin private file system.
        "/gamepad/",
        // `test_feature_availability` (permissions policy tests).
        "/permissions-policy/resources/",
        "/mediacapture-record/",
        "/mediacapture-fromelement/",
        "/webcodecs/",
        "/credential-management/",
        "/webauthn/",
        "/fs/",
        "/file-system-access/",
        // Missing-API batch 3: Pointer Lock, close watchers and invoker
        // commands, the HTML Sanitizer and Trusted Types,
        // `-webkit-text-stroke` (`compat/`).
        "/pointerlock/",
        "/close-watcher/",
        "/html/semantics/the-button-element/",
        "/sanitizer-api/",
        "/trusted-types/",
        "/compat/",
    ],
};

/// CSS syntax and colour parsing tests (CC0). Run with `cargo xtask css`.
pub(crate) const CSS_PARSING_TESTS: Suite = Suite {
    name: "css-parsing-tests",
    url: "https://github.com/SimonSapin/css-parsing-tests.git",
    revision: "203ce36bffd617db7f118c551e32794561fb273d",
    sparse: &[],
};

/// The WebAssembly specification test suite (`.wast` scripts; Apache-2.0).
/// Run with `cargo xtask wasm-spec`.
pub(crate) const WASM_TESTSUITE: Suite = Suite {
    name: "wasm-testsuite",
    url: "https://github.com/WebAssembly/testsuite.git",
    revision: "92a3d806c7d70f5b63f125e6155b8d76304509f1",
    sparse: &[],
};

/// V8's JavaScript tests (BSD-3-Clause), from the read-only GitHub mirror of
/// chromium.googlesource.com/v8/v8. V8 is large, so only the test
/// directories we run and the licence are checked out (partial clone plus
/// sparse checkout). Run with `cargo xtask mjsunit`.
pub(crate) const V8: Suite = Suite {
    name: "v8",
    url: "https://github.com/v8/v8.git",
    revision: "2acc430e0d801093e42e2a73455ecc11ecefc2b3",
    sparse: &["/LICENSE", "/test/mjsunit/"],
};

/// The Khronos WebGL conformance suite (MIT-style Khronos licence). Only the
/// test tree and the licence are checked out. Run with `cargo xtask
/// webgl-cts`.
pub(crate) const WEBGL_CTS: Suite = Suite {
    name: "webgl",
    url: "https://github.com/KhronosGroup/WebGL.git",
    revision: "39443210f7f81db4773eb104facadfb85d05dfa4",
    sparse: &["/LICENSE.txt", "/sdk/tests/"],
};

pub(crate) const ALL: &[&Suite] = &[
    &TEST262,
    &HTML5LIB,
    &WPT,
    &CSS_PARSING_TESTS,
    &WASM_TESTSUITE,
    &V8,
    &WEBGL_CTS,
];

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
        .to_path_buf()
}

pub(crate) fn checkout_dir(suite: &Suite) -> PathBuf {
    workspace_root()
        .join("tests")
        .join("third_party")
        .join(suite.name)
}

fn current_revision(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Returns the checkout directory, failing if the suite is missing or at the wrong revision.
pub(crate) fn require(suite: &Suite) -> Result<PathBuf, String> {
    let dir = checkout_dir(suite);
    match current_revision(&dir) {
        Some(rev) if rev == suite.revision => Ok(dir),
        Some(rev) => Err(format!(
            "{} is at {rev}, expected {}; run `cargo xtask fetch {}`",
            suite.name, suite.revision, suite.name
        )),
        None => Err(format!(
            "{} is not checked out; run `cargo xtask fetch {}`",
            suite.name, suite.name
        )),
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`git {}` failed ({status})", args.join(" ")))
    }
}

/// Shallow-fetches the pinned revision of `suite`. Does nothing if already up to date.
pub(crate) fn fetch(suite: &Suite) -> Result<PathBuf, String> {
    let dir = checkout_dir(suite);
    let up_to_date = current_revision(&dir).as_deref() == Some(suite.revision);
    if up_to_date && suite.sparse.is_empty() {
        eprintln!("xtask: {} already at {}", suite.name, suite.revision);
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    if !dir.join(".git").exists() {
        git(&dir, &["init", "--quiet"])?;
        git(&dir, &["config", "core.longpaths", "true"])?;
        git(&dir, &["config", "core.autocrlf", "false"])?;
    }
    if !suite.sparse.is_empty() {
        // Re-applied on every fetch so that edits to `sparse` take effect.
        let mut args = vec!["sparse-checkout", "set", "--no-cone"];
        args.extend_from_slice(suite.sparse);
        git(&dir, &args)?;
    }
    if !up_to_date {
        eprintln!("xtask: fetching {} @ {}", suite.name, suite.revision);
        let mut args = vec!["fetch", "--quiet", "--depth", "1"];
        if !suite.sparse.is_empty() {
            // Download file contents lazily, only for the sparse paths.
            args.push("--filter=blob:none");
        }
        args.extend([suite.url, suite.revision]);
        git(&dir, &args)?;
    }
    git(
        &dir,
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "--quiet",
            "--force",
            "--detach",
            suite.revision,
        ],
    )?;
    Ok(dir)
}
