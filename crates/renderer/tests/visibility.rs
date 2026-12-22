//! Page Visibility through the whole renderer: `document.visibilityState`
//! and `visibilitychange` when the browser hides and shows the page, no
//! `requestAnimationFrame` callbacks and no frames while hidden, aligned
//! timers, loading in the background, and a frame as soon as the page is
//! shown again.

use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, LoadState, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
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

/// A page that animates with `requestAnimationFrame`, ticks a 10 ms
/// interval, and logs its visibility changes (with the rAF and tick counts
/// seen by each) into the title.
const PAGE: &str = "data:text/html,<!doctype html><title>start</title><p id=p>0</p><script>\
var raf = 0, ticks = 0, log = [];\
var first = document.visibilityState + '/' + document.hidden;\
function frame() { raf++; document.getElementById('p').textContent = raf; requestAnimationFrame(frame); }\
requestAnimationFrame(frame);\
setInterval(function () { ticks++; }, 10);\
document.addEventListener('visibilitychange', function (e) {\
  log.push(document.visibilityState + ':' + document.hidden + ':' + e.bubbles + ':' + e.isTrusted + ':' + raf + ':' + ticks);\
  document.title = first + ' ' + log.join(' ');\
});\
document.title = first;\
</script>";

/// Messages until `cond` holds for the title (or the timeout passes);
/// returns the title and the number of frames seen meanwhile.
fn wait_title(
    r: &RendererHandle,
    timeout: Duration,
    cond: impl Fn(&str) -> bool,
) -> (Option<String>, u32) {
    let deadline = Instant::now() + timeout;
    let mut frames = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return (None, frames);
        }
        match r.recv_timeout(left) {
            Ok(Some(FromRenderer::Title(t))) if cond(&t) => return (Some(t), frames),
            Ok(Some(FromRenderer::FrameReady { .. })) => {
                frames += 1;
                let _ = r.frames().take();
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return (None, frames),
        }
    }
}

/// Counts frames over `d`.
fn frames_during(r: &RendererHandle, d: Duration) -> u32 {
    let (_, frames) = wait_title(r, d, |_| false);
    frames
}

/// `(state, hidden, bubbles, trusted, raf, ticks)` of each logged change.
fn changes(title: &str) -> Vec<(String, bool, bool, bool, u64, u64)> {
    title
        .split(' ')
        .skip(1)
        .map(|c| {
            let f: Vec<&str> = c.split(':').collect();
            (
                f[0].to_owned(),
                f[1] == "true",
                f[2] == "true",
                f[3] == "true",
                f[4].parse().unwrap(),
                f[5].parse().unwrap(),
            )
        })
        .collect()
}

#[test]
fn hidden_pages_report_hidden_and_stop_animation_frames_and_rendering() {
    let r = renderer();
    let out = load_blocking(&r, NavigationId(1), PAGE, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "load did not complete");
    assert!(out.title.starts_with("visible/false"), "{}", out.title);
    // Visible: the rAF loop drives frames.
    assert!(frames_during(&r, Duration::from_millis(500)) >= 3);

    assert!(r.send(ToRenderer::SetHidden(true)));
    let (title, _) = wait_title(&r, Duration::from_secs(10), |t| t.contains("hidden:"));
    let title = title.expect("visibilitychange to hidden");
    let hidden = changes(&title);
    assert_eq!(hidden.len(), 1, "{title}");
    let (state, is_hidden, bubbles, trusted, raf_hidden, ticks_hidden) = hidden[0].clone();
    assert_eq!(
        (state.as_str(), is_hidden, bubbles, trusted),
        ("hidden", true, true, true)
    );

    // Hidden: no frames at all, although the page keeps asking for them.
    assert_eq!(frames_during(&r, Duration::from_millis(2500)), 0);

    assert!(r.send(ToRenderer::SetHidden(false)));
    let (title, frames) = wait_title(&r, Duration::from_secs(10), |t| t.contains("visible:"));
    let title = title.expect("visibilitychange to visible");
    let c = changes(&title);
    assert_eq!(c.len(), 2, "{title}");
    let (state, is_hidden, _, _, raf_visible, ticks_visible) = c[1].clone();
    assert_eq!((state.as_str(), is_hidden), ("visible", false));
    // No animation frame callback ran while hidden.
    assert_eq!(raf_visible, raf_hidden, "{title}");
    // The 10 ms interval ran at most about once a second (~250 times
    // unthrottled), but it did run.
    let ticks = ticks_visible - ticks_hidden;
    assert!(
        (1..=4).contains(&ticks),
        "{ticks} ticks while hidden: {title}"
    );
    // Shown again: frames resume at once.
    let more = frames + frames_during(&r, Duration::from_millis(500));
    assert!(more >= 3, "{more} frames after showing");
    let _ = r.shutdown();
}

#[test]
fn pages_load_hidden_without_frames_and_render_when_shown() {
    let r = renderer();
    assert!(r.send(ToRenderer::Resize(VIEWPORT)));
    assert!(r.send(ToRenderer::SetHidden(true)));
    assert!(r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: PAGE.into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut complete, mut frames, mut title) = (false, 0, String::new());
    while Instant::now() < deadline && !complete {
        match r.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(FromRenderer::LoadState {
                state: LoadState::Complete,
                ..
            })) => complete = true,
            Ok(Some(FromRenderer::FrameReady { .. })) => frames += 1,
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(complete, "a hidden page completes loading");
    // A document created hidden starts hidden, without an event.
    assert_eq!(title, "hidden/true");
    assert_eq!(frames + frames_during(&r, Duration::from_millis(500)), 0);

    let shown = Instant::now();
    assert!(r.send(ToRenderer::SetHidden(false)));
    let deadline = shown + Duration::from_secs(10);
    let mut first = None;
    while Instant::now() < deadline && first.is_none() {
        if let Ok(Some(FromRenderer::FrameReady { .. })) =
            r.recv_timeout(Duration::from_millis(100))
        {
            first = r.frames().take();
        }
    }
    let frame = first.expect("a frame once shown");
    assert!(!frame.list.is_empty());
    assert!(shown.elapsed() < Duration::from_secs(5));
    let _ = r.shutdown();
}

/// `DOMContentLoaded` is reported before the load ends even when both
/// happen in one turn (a small page in a hidden tab): DevTools clients
/// wait for `Page.domContentEventFired`.
#[test]
fn fast_pages_report_interactive_before_complete() {
    let r = renderer();
    assert!(r.send(ToRenderer::Resize(VIEWPORT)));
    assert!(r.send(ToRenderer::SetHidden(true)));
    assert!(r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: "data:text/html,<!doctype html><title>t</title><p>hi".into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut states = Vec::new();
    while Instant::now() < deadline && !states.contains(&LoadState::Complete) {
        match r.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(FromRenderer::LoadState { state, .. })) => states.push(state),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert_eq!(
        states,
        [
            LoadState::Loading,
            LoadState::Interactive,
            LoadState::Complete
        ]
    );
}

/// The load of a page whose scripts never rest is complete with its `load`
/// event: only [`LoadState::Settled`] waits for them (a second at most).
#[test]
fn busy_pages_complete_with_their_load_event() {
    let r = renderer();
    assert!(r.send(ToRenderer::Resize(VIEWPORT)));
    assert!(r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: PAGE.into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut states = Vec::new();
    while Instant::now() < deadline
        && states
            .last()
            .is_none_or(|s: &(_, _)| s.0 != LoadState::Settled)
    {
        match r.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(FromRenderer::LoadState { state, .. })) => states.push((state, Instant::now())),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let order: Vec<LoadState> = states.iter().map(|s| s.0).collect();
    assert_eq!(
        order,
        [
            LoadState::Loading,
            LoadState::Interactive,
            LoadState::Complete,
            LoadState::Settled
        ]
    );
    let waited = states[3].1 - states[2].1;
    assert!(waited > Duration::from_millis(500), "{waited:?}");
    let _ = r.shutdown();
}
