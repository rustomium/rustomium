//! Performance tracing through the whole renderer: `ToRenderer::Trace`
//! starts recording and collects script, style, layout and paint spans
//! (see `rustomium_base::trace`).

use std::time::{Duration, Instant};

use rustomium_base::trace::{Control, Phase};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 300.0,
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

/// A page whose timer changes the DOM (a restyle and relayout after load).
const PAGE: &str = "data:text/html,<!doctype html><style>p { color: green }</style><p id=p>0</p><script>\
function work(n) { return n < 2 ? n : work(n - 1) + work(n - 2); }\
setTimeout(function tick() { document.getElementById('p').textContent = work(15); document.title = 'done'; }, 10);\
</script>";

/// The tests share the process-wide trace switch.
static TRACING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Starts tracing in `r`, runs `f`, and returns the recorded events.
fn traced(r: &RendererHandle, f: impl FnOnce()) -> Vec<rustomium_base::trace::Event> {
    assert!(r.send(ToRenderer::Trace(Control::Start)));
    f();
    assert!(r.send(ToRenderer::Trace(Control::Collect { stop: true })));
    let mut chunks = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Trace(chunk))) = r.recv_timeout(Duration::from_millis(200)) {
            let last = chunk.last;
            chunks.push(*chunk);
            if last {
                break;
            }
        }
    }
    assert!(chunks.last().is_some_and(|c| c.last), "no trace answer");
    chunks
        .into_iter()
        .flat_map(|c| c.threads)
        .flat_map(|t| t.events)
        .collect()
}

/// An endless animation of an element without a box (`display:
/// contents`): it changes nothing on screen, so no frames are drawn, and
/// the timeline is sampled at most once per frame interval (not in a busy
/// loop).
#[test]
fn animations_of_elements_without_boxes_draw_no_frames() {
    let _guard = TRACING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let r = renderer();
    let page = "data:text/html,<!doctype html><style>@keyframes spin { from { opacity: 0 } to { opacity: 1 } } %23s { display: contents; animation: spin 1s linear infinite }</style><p>text<span id=s><b>x</b></span>";
    let out = load_blocking(&r, NavigationId(1), page, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    while let Ok(Some(_)) = r.recv_timeout(Duration::from_millis(300)) {}
    let mut frames = 0;
    let events = traced(&r, || {
        let until = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < until {
            if let Ok(Some(FromRenderer::FrameReady { .. })) =
                r.recv_timeout(Duration::from_millis(50))
            {
                let _ = r.frames().take();
                frames += 1;
            }
        }
    });
    let ticks = events.iter().filter(|e| e.name == "Animation tick").count();
    assert_eq!(frames, 0, "frames for an invisible animation");
    assert!((1..=100).contains(&ticks), "{ticks} animation ticks in 1 s");
}

#[test]
fn a_renderer_records_script_style_layout_and_paint_spans() {
    let _guard = TRACING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let r = renderer();
    assert!(r.send(ToRenderer::Trace(Control::Start)));
    let out = load_blocking(&r, NavigationId(1), PAGE, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    // The timer's change is rendered.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut frames_after_title = 0;
    let mut titled = out.title == "done";
    while frames_after_title < 1 && Instant::now() < deadline {
        match r.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(FromRenderer::Title(t))) if t == "done" => titled = true,
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                let _ = r.frames().take();
                if titled {
                    frames_after_title += 1;
                }
            }
            _ => {}
        }
    }
    assert!(r.send(ToRenderer::Trace(Control::Collect { stop: true })));
    let mut chunks = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(Some(FromRenderer::Trace(chunk))) = r.recv_timeout(Duration::from_millis(200)) {
            let last = chunk.last;
            chunks.push(*chunk);
            if last {
                break;
            }
        }
    }
    assert!(chunks.last().is_some_and(|c| c.last), "no trace answer");
    let events: Vec<_> = chunks
        .iter()
        .flat_map(|c| &c.threads)
        .flat_map(|t| &t.events)
        .collect();
    let has = |name: &str| events.iter().any(|e| e.name == name);
    for name in [
        "Parse HTML",
        "Evaluate script",
        "Compile script",
        "Task: timer",
        "Restyle",
        "Collect rules",
        "Match and cascade (all elements)",
        "Layout",
        "Paint",
        "Frame",
    ] {
        assert!(has(name), "no {name:?} span in {:?}", {
            let mut n: Vec<&str> = events.iter().map(|e| &*e.name).collect();
            n.sort_unstable();
            n.dedup();
            n
        });
    }
    // The page's timer span names its function and script; restyles
    // carry element counts.
    let timers: Vec<_> = events.iter().filter(|e| e.name == "Task: timer").collect();
    assert!(timers.iter().all(|e| e.phase == Phase::Complete));
    assert!(
        timers.iter().any(|e| e
            .args
            .iter()
            .any(|(k, v)| k == "function" && format!("{v:?}").contains("tick"))),
        "{:?}",
        timers.iter().map(|e| &e.args).collect::<Vec<_>>()
    );
    let cascade = events
        .iter()
        .find(|e| e.name == "Match and cascade (all elements)")
        .expect("cascade");
    assert!(
        cascade
            .args
            .iter()
            .any(|(k, v)| k == "elements"
                && matches!(v, rustomium_base::trace::Arg::Int(n) if *n >= 4)),
        "{:?}",
        cascade.args
    );
    // Stopped: nothing more is recorded.
    assert!(!rustomium_base::trace::enabled());
}
