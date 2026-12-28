//! `cargo xtask webgl-cts [dir…] [--webgl2] [--list]`: runs the Khronos
//! WebGL conformance suite (`cargo xtask fetch webgl`) in process.
//!
//! Each test page runs like a WPT page (the in-process server, the
//! renderer's layout host) with WebGL backed by the GL service on a
//! headless wgpu device (`docs/design-webgl.md`): the same translator,
//! state machine and executor the browser uses, without IPC. A
//! `webglTestHarness` defined before the page's scripts collects the
//! results `js-test-pre.js` reports.
//!
//! Without arguments a representative subset of `conformance/` runs (and
//! `conformance2/` with `--webgl2`); directory arguments (relative to
//! `sdk/tests/`) select others. Prints per-directory and total pass rates.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rustomium_script::{Page, PageOptions};
use rustomium_webgl::context::Transport;
use rustomium_webgl::protocol::{FromGl, ToGl};
use rustomium_webgl_gpu::{Gpu, Service, SurfaceStore};
use serde_json::Value;

/// The default subset (WebGL 1).
const SUBSET: &[&str] = &[
    "conformance/attribs",
    "conformance/buffers",
    "conformance/canvas",
    "conformance/context",
    "conformance/extensions",
    "conformance/glsl/misc",
    "conformance/glsl/functions",
    "conformance/limits",
    "conformance/misc",
    "conformance/programs",
    "conformance/reading",
    "conformance/renderbuffers",
    "conformance/rendering",
    "conformance/state",
    "conformance/textures/misc",
    "conformance/typedarrays",
    "conformance/uniforms",
];
/// Added with `--webgl2`.
const SUBSET2: &[&str] = &[
    "conformance2/attribs",
    "conformance2/buffers",
    "conformance2/context",
    "conformance2/glsl3",
    "conformance2/misc",
    "conformance2/programs",
    "conformance2/reading",
    "conformance2/renderbuffers",
    "conformance2/rendering",
    "conformance2/samplers",
    "conformance2/state",
    "conformance2/textures/misc",
    "conformance2/uniforms",
    "conformance2/vertex_arrays",
];

/// Defines the harness the tests report to (`js-test-pre.js` reads
/// `window.parent.webglTestHarness` when it loads).
const HARNESS: &str = r#"<script>
window.webglTestHarness = {
  pass: 0, fail: 0, skip: 0, failures: [],
  reportResults(url, success, msg, skipped) {
    if (skipped) { this.skip++; return; }
    if (success) { this.pass++; } else { this.fail++; if (this.failures.length < 5) this.failures.push(String(msg).slice(0, 300)); }
  },
  notifyFinished(url) {
    console.log('__WPT_RESULTS__' + JSON.stringify({ pass: this.pass, fail: this.fail, skip: this.skip, failures: this.failures }));
  },
};
</script>"#;

/// The GL link of the runner: the service runs on this thread.
struct Direct {
    svc: RefCell<Service>,
    pending: RefCell<Vec<FromGl>>,
}

impl Transport for Direct {
    fn send(&self, msg: ToGl) -> bool {
        let r = self.svc.borrow_mut().handle(msg);
        self.pending.borrow_mut().extend(r);
        true
    }
    fn call(&self, msg: ToGl, want: &dyn Fn(&FromGl) -> bool) -> Option<FromGl> {
        let r = self.svc.borrow_mut().handle(msg);
        let mut found = None;
        for m in r {
            if found.is_none() && want(&m) {
                found = Some(m);
            } else {
                self.pending.borrow_mut().push(m);
            }
        }
        found
    }
    fn poll(&self) -> Vec<FromGl> {
        std::mem::take(&mut *self.pending.borrow_mut())
    }
    fn requeue(&self, msgs: Vec<FromGl>) {
        self.pending.borrow_mut().extend(msgs);
    }
}

fn gpu() -> Result<Gpu, String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .map_err(|e| format!("no GPU adapter: {e}"))?;
    let wanted = wgpu::Features::FLOAT32_FILTERABLE | wgpu::Features::FLOAT32_BLENDABLE;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("webgl-cts"),
        required_features: adapter.features() & wanted,
        required_limits: wgpu::Limits {
            max_vertex_buffers: adapter.limits().max_vertex_buffers.clamp(8, 16),
            ..Default::default()
        },
        ..Default::default()
    }))
    .map_err(|e| e.to_string())?;
    device.on_uncaptured_error(Arc::new(|e| eprintln!("xtask: uncaptured GPU error: {e}")));
    Ok(Gpu {
        device,
        queue,
        lost: Arc::new(AtomicBool::new(false)),
    })
}

/// The test pages listed by `dir/00_test_list.txt` (recursively).
fn list(root: &Path, dir: &str, out: &mut Vec<String>) {
    let Ok(text) = std::fs::read_to_string(root.join(dir).join("00_test_list.txt")) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        // Options such as `--min-version 1.0.3` precede the name.
        let name = line.split_whitespace().last().unwrap_or("");
        let path = format!("{dir}/{name}");
        if name.ends_with(".txt") {
            let sub = path.trim_end_matches("/00_test_list.txt").to_string();
            list(root, &sub, out);
        } else if name.ends_with(".html") {
            out.push(path);
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    files: usize,
    files_passed: usize,
    pass: u64,
    fail: u64,
}

fn run_page(
    root: &Path,
    rel: &str,
    transport: &Rc<Direct>,
) -> Result<(u64, u64, Vec<String>), String> {
    let html = std::fs::read_to_string(root.join(rel)).map_err(|e| e.to_string())?;
    let html = format!("{HARNESS}{html}");
    rustomium_bindings::canvas::set_image_decoder(
        rustomium_renderer::image_decode::decode_for_script,
    );
    let url = format!("{}/{rel}", crate::wpt::ORIGIN);
    let view = Rc::new(crate::wpt_serve::WptView::new(root, &url));
    let t: Rc<dyn Transport> = transport.clone();
    view.set_webgl(Some(t));
    let host: Rc<dyn rustomium_script::ViewHost> = view.clone();
    let mut page = Page::new(PageOptions {
        url: url.clone(),
        scripting: true,
        host: Box::new(crate::wpt::WptHost {
            url: String::new(),
            root: root.to_path_buf(),
            agent: crate::wpt::AgentSlot::default(),
            missing: Default::default(),
        }),
        console_to_stderr: std::env::var_os("WEBGL_CTS_LOG").is_some(),
        view: Some(host),
    });
    view.set_env(page.env());
    page.set_step_limit(Some(crate::wpt::STEP_BUDGET * 4));
    let _watchdog =
        crate::wpt::watchdog(page.interrupt_handle(), std::time::Duration::from_secs(120));
    page.set_load_delayed(true);
    page.feed(&html);
    page.finish();
    // Contexts present after each round of tasks, as in the renderer
    // (preserveDrawingBuffer: false clears after compositing).
    let console = crate::wpt::drive(&mut page, &view, 120_000.0, &mut |p| {
        rustomium_bindings::webgl::present_all(p.env())
    });
    let results = console
        .iter()
        .find_map(|m| m.text.strip_prefix("__WPT_RESULTS__"))
        .and_then(|j| serde_json::from_str::<Value>(j).ok());
    drop(page);
    // Contexts the page left behind die with it; drop their notices.
    transport.pending.borrow_mut().clear();
    let Some(r) = results else {
        return Err("no results (timeout or script error)".into());
    };
    let failures = r["failures"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok((
        r["pass"].as_u64().unwrap_or(0),
        r["fail"].as_u64().unwrap_or(0),
        failures,
    ))
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    // Like a renderer's page thread (debug frames of the translator are
    // large): run on a thread with a big stack.
    let args = args.to_vec();
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run_inner(&args))
        .map(|t| t.join().unwrap_or(ExitCode::FAILURE))
        .unwrap_or(ExitCode::FAILURE)
}

fn run_inner(args: &[String]) -> ExitCode {
    let root: PathBuf = crate::suites::checkout_dir(&crate::suites::WEBGL_CTS)
        .join("sdk")
        .join("tests");
    if !root.join("conformance").exists() {
        eprintln!("xtask: the WebGL suite is missing; run `cargo xtask fetch webgl`");
        return ExitCode::FAILURE;
    }
    let webgl2 = args.iter().any(|a| a == "--webgl2");
    let verbose = args.iter().any(|a| a == "-v" || a == "--verbose");
    let mut dirs: Vec<String> = args
        .iter()
        .filter(|a| !a.starts_with("--") && *a != "-v")
        .cloned()
        .collect();
    if dirs.is_empty() {
        dirs = SUBSET.iter().map(|s| s.to_string()).collect();
        if webgl2 {
            dirs.extend(SUBSET2.iter().map(|s| s.to_string()));
        }
    }
    let gpu = match gpu() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let transport = Rc::new(Direct {
        svc: RefCell::new(Service::new(gpu, SurfaceStore::default(), 1)),
        pending: RefCell::new(Vec::new()),
    });
    let mut by_dir: BTreeMap<String, Tally> = BTreeMap::new();
    let mut total = Tally::default();
    for dir in &dirs {
        let mut pages = Vec::new();
        list(&root, dir, &mut pages);
        if pages.is_empty() && dir.ends_with(".html") {
            pages.push(dir.clone());
        }
        for p in pages {
            let t = by_dir.entry(dir.clone()).or_default();
            t.files += 1;
            total.files += 1;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_page(&root, &p, &transport)
            }))
            .unwrap_or_else(|_| Err("PANIC (a renderer would crash)".into()));
            match outcome {
                Ok((pass, fail, failures)) => {
                    t.pass += pass;
                    t.fail += fail;
                    total.pass += pass;
                    total.fail += fail;
                    if fail == 0 && pass > 0 {
                        t.files_passed += 1;
                        total.files_passed += 1;
                    }
                    if verbose || (fail > 0 && std::env::var_os("WEBGL_CTS_FAILURES").is_some()) {
                        println!("{p}: {pass} pass, {fail} fail");
                        for f in failures {
                            println!("    {f}");
                        }
                    }
                }
                Err(e) => {
                    if verbose || std::env::var_os("WEBGL_CTS_FAILURES").is_some() {
                        println!("{p}: {e}");
                    }
                }
            }
        }
    }
    let pct = |a: u64, b: u64| {
        if b == 0 {
            0.0
        } else {
            a as f64 * 100.0 / b as f64
        }
    };
    println!(
        "\n{:<34} {:>6} {:>13} {:>16}",
        "directory", "files", "files passed", "subtests passed"
    );
    for (d, t) in &by_dir {
        println!(
            "{:<34} {:>6} {:>6} ({:>4.1}%) {:>7}/{:<7} ({:>4.1}%)",
            d,
            t.files,
            t.files_passed,
            pct(t.files_passed as u64, t.files as u64),
            t.pass,
            t.pass + t.fail,
            pct(t.pass, t.pass + t.fail)
        );
    }
    println!(
        "{:<34} {:>6} {:>6} ({:>4.1}%) {:>7}/{:<7} ({:>4.1}%)",
        "total",
        total.files,
        total.files_passed,
        pct(total.files_passed as u64, total.files as u64),
        total.pass,
        total.pass + total.fail,
        pct(total.pass, total.pass + total.fail)
    );
    ExitCode::SUCCESS
}
