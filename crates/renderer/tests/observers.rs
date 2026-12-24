//! IntersectionObserver and ResizeObserver through the whole renderer: the
//! observation steps run in the rendering steps on the real layout
//! (intersections on scroll, thresholds, `rootMargin`, explicit roots
//! with overflow clipping, `display: none`, targets in an iframe; resizes
//! on layout changes, the box options, the loop error), and
//! `<img loading=lazy>` loads as it comes near the viewport. Test pages
//! report through `document.title`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer")
}

/// Loads `html` as a `data:` page; returns the renderer and the title.
fn load(html: &str) -> (RendererHandle, String) {
    let r = renderer();
    let url = format!(
        "data:text/html,{}",
        html.replace('%', "%25").replace('#', "%23")
    );
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    TITLE.with(|t| t.borrow_mut().clone_from(&out.title));
    (r, out.title)
}

thread_local! {
    /// The last title seen (the load's, then each title message).
    static TITLE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Waits until the title satisfies `cond` (frames are consumed meanwhile).
fn wait_title(r: &RendererHandle, cond: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = TITLE.with(|t| t.borrow().clone());
    if cond(&last) {
        return last;
    }
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; last title {last:?}");
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) => {
                TITLE.with(|s| s.borrow_mut().clone_from(&t));
                if cond(&t) {
                    return t;
                }
                last = t;
            }
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => panic!("no title; last title {last:?}"),
        }
    }
}

/// The browser scrolls the document (as a wheel or the scrollbar would).
fn scroll(r: &RendererHandle, y: f32) {
    assert!(r.send(ToRenderer::Scroll { x: 0.0, y }));
}

/// Logs each intersection entry of `#t` as
/// `isIntersecting:ratio(2 decimals):top` into `log`, shown in the title.
const LOGGER: &str = "<script>\
var log = [];\
function show() { document.title = log.join(' '); }\
function entry(e) { return (e.isIntersecting ? 'in' : 'out') + ':' + e.intersectionRatio.toFixed(2) + ':' + Math.round(e.boundingClientRect.top); }\
</script>";

#[test]
fn intersections_follow_scrolling_and_thresholds() {
    let page = format!(
        "<!doctype html><title>start</title><style>body {{ margin: 0 }} #t {{ position: absolute; top: 1000px; height: 100px; width: 100px }}</style>\
<div style='height: 3000px'></div><div id=t></div>{LOGGER}<script>\
new IntersectionObserver(function (es) {{ for (var e of es) log.push(entry(e)); show(); }}, {{ threshold: [0, 0.5, 1] }})\
.observe(document.getElementById('t'));\
</script>"
    );
    let (r, _) = load(&page);
    // The initial notification: below the fold.
    let t = wait_title(&r, |t| t.starts_with("out:"));
    assert_eq!(t, "out:0.00:1000");
    // Half of it in view (viewport bottom at 1050).
    scroll(&r, 450.0);
    let t = wait_title(&r, |t| t.split(' ').count() == 2);
    assert_eq!(t, "out:0.00:1000 in:0.50:550");
    // All of it.
    scroll(&r, 600.0);
    let t = wait_title(&r, |t| t.split(' ').count() == 3);
    assert_eq!(t, "out:0.00:1000 in:0.50:550 in:1.00:400");
    // Scrolled past: no longer intersecting.
    scroll(&r, 1500.0);
    let t = wait_title(&r, |t| t.split(' ').count() == 4);
    assert!(t.ends_with(" out:0.00:-500"), "{t}");
    let _ = r.shutdown();
}

#[test]
fn root_margin_grows_the_viewport() {
    let page = format!(
        "<!doctype html><title>start</title><style>body {{ margin: 0 }} #t {{ position: absolute; top: 700px; height: 50px; width: 50px }}</style>\
<div style='height: 3000px'></div><div id=t></div>{LOGGER}<script>\
var t = document.getElementById('t');\
var a = [], b = [];\
new IntersectionObserver(function (es) {{ for (var e of es) a.push(entry(e) + ':' + e.rootBounds.height); document.title = a.join(' ') + ' | ' + b.join(' '); }}, {{ rootMargin: '200px 0px' }}).observe(t);\
new IntersectionObserver(function (es) {{ for (var e of es) b.push(entry(e)); document.title = a.join(' ') + ' | ' + b.join(' '); }}).observe(t);\
</script>"
    );
    let (r, _) = load(&page);
    let t = wait_title(&r, |t| {
        !t.starts_with(" |") && !t.ends_with("| ") && t.contains('|')
    });
    assert_eq!(t, "in:1.00:700:1000 | out:0.00:700");
    let _ = r.shutdown();
}

#[test]
fn explicit_roots_clip_by_their_scrollport_and_overflow_ancestors() {
    // `#s` scrolls; `#t` sits below its scrollport. `#c` clips `#u`
    // (overflow: hidden) although `#u` is inside the viewport.
    let page = format!(
        "<!doctype html><title>start</title><style>body {{ margin: 0 }}\
#s {{ height: 100px; width: 200px; overflow: auto }} #t {{ margin-top: 300px; height: 50px }}\
#c {{ height: 50px; width: 50px; overflow: hidden }} #u {{ margin-left: 100px; height: 20px; width: 20px }}</style>\
<div id=s><div id=t></div><div style='height: 500px'></div></div><div id=c><div id=u></div></div>{LOGGER}<script>\
var s = document.getElementById('s');\
var rootLog = [], clipLog = [];\
function title() {{ document.title = rootLog.join(' ') + ' | ' + clipLog.join(' '); }}\
new IntersectionObserver(function (es) {{\
  for (var e of es) rootLog.push(entry(e) + ':' + Math.round(e.intersectionRect.height) + ':' + Math.round(e.rootBounds.height));\
  title();\
  if (rootLog.length == 1) s.scrollTop = 275;\
}}, {{ root: s }}).observe(document.getElementById('t'));\
new IntersectionObserver(function (es) {{ for (var e of es) clipLog.push(entry(e)); title(); }}).observe(document.getElementById('u'));\
</script>"
    );
    let (r, _) = load(&page);
    let t = wait_title(&r, |t| {
        t.split(" | ").next().unwrap_or("").split(' ').count() == 2 && !t.ends_with("| ")
    });
    // Scrolled by 275: the target (300..350) is all in the scrollport.
    assert_eq!(t, "out:0.00:300:0:100 in:1.00:25:50:100 | out:0.00:100");
    let _ = r.shutdown();
}

#[test]
fn display_none_targets_do_not_intersect() {
    let page = format!(
        "<!doctype html><title>start</title><div id=t style='height: 50px'></div>{LOGGER}<script>\
var t = document.getElementById('t');\
new IntersectionObserver(function (es) {{\
  for (var e of es) log.push(entry(e) + ':' + e.rootBounds.width + 'x' + e.rootBounds.height);\
  show();\
  if (log.length == 1) t.style.display = 'none';\
}}).observe(t);\
</script>"
    );
    let (r, _) = load(&page);
    let t = wait_title(&r, |t| t.split(' ').count() == 2);
    assert_eq!(t, "in:1.00:8:800x600 out:0.00:0:0x0");
    let _ = r.shutdown();
}

#[test]
fn targets_in_iframes_intersect_with_the_top_level_viewport() {
    // The frame is at y = 1000; its target at y = 20 inside it. The
    // implicit root is the top-level viewport.
    let page = "<!doctype html><title>start</title><style>body { margin: 0 } iframe { display: block; border: 0; width: 200px; height: 100px }</style>\
<div style='height: 1000px'></div><iframe srcdoc=\"<style>body { margin: 0 }</style><div style='height: 20px'></div><div id=t style='height: 40px'></div>\"></iframe>\
<div style='height: 2000px'></div><script>\
var log = [];\
addEventListener('load', function () {\
  var t = frames[0].document.getElementById('t');\
  new IntersectionObserver(function (es) {\
    for (var e of es) log.push((e.isIntersecting ? 'in' : 'out') + ':' + Math.round(e.boundingClientRect.top) + ':' + Math.round(e.intersectionRect.height) + ':' + (e.rootBounds ? e.rootBounds.height : 'null'));\
    document.title = log.join(' ');\
  }).observe(t);\
});\
</script>";
    let (r, _) = load(page);
    let t = wait_title(&r, |t| t.starts_with("out:"));
    // Frame coordinates for the target; the top-level viewport as root.
    assert_eq!(t, "out:20:0:600");
    // Frame top at 1000 - 430 = 570: the target (590..630) is cut at 600.
    scroll(&r, 430.0);
    let t = wait_title(&r, |t| t.split(' ').count() == 2);
    assert_eq!(t, "out:20:0:600 in:20:10:600");
    let _ = r.shutdown();
}

#[test]
fn resize_observers_report_layout_changes_and_boxes() {
    let page = "<!doctype html><title>start</title><style>#t { width: 100px; height: 50px; padding: 5px; border: 2px solid }</style>\
<div id=t></div><script>\
var t = document.getElementById('t'), log = [];\
function sz(s) { return s[0].inlineSize + 'x' + s[0].blockSize; }\
new ResizeObserver(function (es) {\
  for (var e of es) log.push('c' + e.contentRect.x + ',' + e.contentRect.y + ',' + e.contentRect.width + 'x' + e.contentRect.height + '/' + sz(e.contentBoxSize) + '/' + sz(e.borderBoxSize) + '/' + sz(e.devicePixelContentBoxSize));\
  document.title = log.join(' ');\
  if (log.length == 1) setTimeout(function () { t.style.width = '150px'; });\
}).observe(t);\
var b = [];\
new ResizeObserver(function (es) { b.push(sz(es[0].borderBoxSize)); }, {}).observe(t, { box: 'border-box' });\
</script>";
    let (r, _) = load(page);
    let t = wait_title(&r, |t| t.split(' ').count() == 2);
    assert_eq!(
        t,
        "c5,5,100x50/100x50/114x64/100x50 c5,5,150x50/150x50/164x64/150x50"
    );
    let _ = r.shutdown();
}

#[test]
fn resize_loops_report_the_loop_error_and_deliver_later() {
    // Each notification grows the target: the second change in the same
    // frame is not delivered (same depth) and the error is reported.
    let page = "<!doctype html><title>start</title><div id=t style='width: 10px; height: 10px'></div><script>\
var t = document.getElementById('t'), n = 0, errors = [];\
addEventListener('error', function (e) { errors.push(e.message); });\
new ResizeObserver(function () {\
  n++;\
  if (n < 3) t.style.width = (10 + n * 10) + 'px';\
  document.title = n + ' ' + errors.join(',');\
}).observe(t);\
</script>";
    let (r, _) = load(page);
    let t = wait_title(&r, |t| t.starts_with("3 "));
    assert!(
        t.contains("ResizeObserver loop completed with undelivered notifications."),
        "{t}"
    );
    let _ = r.shutdown();
}

fn pages() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pages")
}

#[test]
fn lazy_images_load_near_the_viewport() {
    let r = renderer();
    let path = pages().join("lazy-images.html");
    let url = format!(
        "file:///{}",
        path.display()
            .to_string()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete);
    TITLE.with(|t| t.borrow_mut().clone_from(&out.title));
    // In the viewport and within the margin below it: loaded; far below
    // and `display: none`: not yet.
    let t = wait_title(&r, |t| {
        t.contains("near=1") && t.contains("margin=1") && t.contains("eager=1")
    });
    assert_eq!(t, "lazy: near=1 margin=1 far=0 hidden=0 eager=1");
    scroll(&r, 3000.0);
    let t = wait_title(&r, |t| t.contains("far=1"));
    assert_eq!(t, "lazy: near=1 margin=1 far=1 hidden=0 eager=1");
    let _ = r.shutdown();
}

/// `scrollIntoView` counts for each scroll container only what it really
/// scrolls: a tall `overflow: hidden` box around the page (Discord's
/// `<main>`) has nothing to scroll and moves nothing.
#[test]
fn scroll_into_view_passes_boxes_that_cannot_scroll() {
    let (r, title) = load(
        "<!doctype html><style>body{margin:0} div{height:2000px}</style>\
<main style='overflow:hidden'><div></div><p id=a style='height:100px;margin:0'></p><div></div></main>\
<section id=s style='overflow:hidden;height:300px'><p id=b style='height:100px;margin:0'></p><div></div></section><div></div>\
<script>\
const at = (e, block) => { scrollTo(0, 0); s.scrollTop = 0; e.scrollIntoView({ block }); return scrollY + '/' + s.scrollTop; };\
document.title = [at(a, 'center'), at(a, 'end'), at(b, 'center'), at(b, 'start')].join();\
</script>",
    );
    assert_eq!(title, "1750/0,1500/0,3850/0,4100/0");
    drop(r);
}
