//! Screen capture in the browser (`getDisplayMedia()`, Screen Capture):
//! the surfaces the picker offers and their capture.
//!
//! Screens and windows are grabbed in the browser process (on Windows
//! through Windows.Graphics.Capture, [`windows`]), not in the sandboxed
//! capture process: its job forbids the foreign window handles a window
//! capture needs. Each capture runs on a thread of its own that converts
//! the pictures to I420 and writes them, at the track's size and rate,
//! into a ring the renderer's media process reads (as a camera's).
//!
//! Linux (the PipeWire screen-cast portal) and macOS (ScreenCaptureKit)
//! have no grabber yet: no surface is offered and requests are refused
//! with `NotSupportedError` (synthetic devices still work everywhere).

#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
use rustomium_media::capture::display::{Bgra, bgra_to_i420};
use rustomium_media::capture::display::{
    DisplayOptions, DisplayRing, DisplaySurface, DisplayTrack, display_fps, display_settings,
    display_size, display_track,
};
use rustomium_media::capture::request::{CaptureError, CaptureRequest, GrantedTrack};
use rustomium_media::capture::{DeviceKind, SourceRing};

/// A surface the picker offers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Surface {
    /// A screen or a window.
    pub surface: DisplaySurface,
    /// The OS's handle (`HMONITOR`, `HWND`).
    pub handle: usize,
    /// What the picker shows.
    pub label: String,
    /// Its size in physical pixels.
    pub size: (u32, u32),
    /// Its device pixel ratio.
    pub pixel_ratio: f64,
    /// A window of the browser itself.
    pub own: bool,
    /// The main screen.
    pub primary: bool,
}

/// What a grab found.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum Grab {
    /// A new picture (handed over).
    New,
    /// Nothing new.
    Same,
    /// The surface is gone (its window closed).
    Gone,
}

/// The screens and windows the picker offers for `o` (the requesting
/// tab's own windows only when the page did not exclude them).
pub(crate) fn surfaces(o: &DisplayOptions) -> Vec<Surface> {
    #[cfg(windows)]
    let all = windows::surfaces();
    #[cfg(not(windows))]
    let all: Vec<Surface> = Vec::new();
    filter(all, o)
}

fn filter(all: Vec<Surface>, o: &DisplayOptions) -> Vec<Surface> {
    let mut out: Vec<Surface> = all
        .into_iter()
        .filter(|s| !(o.exclude_monitors && s.surface == DisplaySurface::Monitor))
        .filter(|s| !(o.exclude_self && s.own))
        .collect();
    // The kind the page prefers first.
    if let Some(p) = o.surface {
        out.sort_by_key(|s| s.surface != p);
    }
    out
}

/// Whether this platform can capture screens and windows.
pub(crate) fn supported() -> bool {
    cfg!(windows)
}

struct Running {
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    running: HashMap<u64, Running>,
    /// Captures whose surface went away (their window closed).
    ended: Vec<u64>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    f(g.get_or_insert_with(State::default))
}

/// A started capture: the track, and the ring to hand to the media
/// process.
pub(crate) struct Started {
    pub track: GrantedTrack,
    pub ring: rustomium_ipc::os::SharedMemory,
    pub layout: SourceRing,
}

/// How long a capture may take to start.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts capturing `surface` for `request` (blocks until the first
/// picture's size is known): the size and rate follow the request's
/// video constraints.
pub(crate) fn start(surface: &Surface, request: &CaptureRequest) -> Result<Started, CaptureError> {
    let c = request.video.clone().unwrap_or_default();
    let fps = display_fps(&c).map_err(CaptureError::overconstrained)?;
    let size = display_size(surface.size, &c).map_err(CaptureError::overconstrained)?;
    // I420 wants even sides.
    let size = ((size.0 & !1).max(2), (size.1 & !1).max(2));
    let (ring, shm, layout) = DisplayRing::create(size).map_err(|e| {
        eprintln!("rustomium: screen capture: {e}");
        CaptureError::new("AbortError", "Starting videoinput failed")
    })?;
    let source = rustomium_media::capture::random_source_id();
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let s = surface.clone();
    let thread_stop = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("rustomium-screen-capture".into())
        .spawn(move || run(source, &s, ring, fps, &thread_stop, &tx));
    if spawned.is_err() {
        return Err(CaptureError::new(
            "AbortError",
            "Starting videoinput failed",
        ));
    }
    match rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("rustomium: screen capture: {e}");
            return Err(CaptureError::new(
                "NotReadableError",
                "Could not start video source",
            ));
        }
        Err(_) => {
            stop.store(true, Ordering::Release);
            return Err(CaptureError::new(
                "AbortError",
                "Timeout starting video source",
            ));
        }
    }
    with(|st| st.running.insert(source, Running { stop }));
    let (label, device_id) = match surface.surface {
        DisplaySurface::Monitor => (
            surface.label.clone(),
            format!("screen:{}:0", surface.handle),
        ),
        _ => (
            surface.label.clone(),
            format!("window:{}:0", surface.handle),
        ),
    };
    let track = display_track(
        source,
        DeviceKind::VideoInput,
        &label,
        &device_id,
        display_settings(size, fps, surface.size),
        DisplayTrack {
            surface: surface.surface,
            logical: true,
            cursor: "always".into(),
            pixel_ratio: surface.pixel_ratio,
            suppress_local_audio_playback: false,
            restrict_own_audio: false,
        },
    );
    Ok(Started {
        track,
        ring: shm,
        layout,
    })
}

/// The capture thread: grabs `surface` and writes `fps` frames a second
/// until stopped or the surface is gone.
#[cfg_attr(not(windows), allow(unused_variables, unused_mut))]
fn run(
    source: u64,
    surface: &Surface,
    mut ring: DisplayRing,
    fps: u32,
    stop: &AtomicBool,
    started: &mpsc::Sender<Result<(), String>>,
) {
    #[cfg(windows)]
    {
        let mut grabber = match windows::Grabber::open(surface, true) {
            Ok(g) => {
                let _ = started.send(Ok(()));
                g
            }
            Err(e) => {
                let _ = started.send(Err(e));
                return;
            }
        };
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        let size = ring.size();
        let mut i420 = Vec::new();
        let mut have = false;
        let begin = Instant::now();
        let mut n = 0u32;
        while !stop.load(Ordering::Acquire) {
            let grab = grabber.grab(&mut |bgra: Bgra<'_>| bgra_to_i420(&bgra, size, &mut i420));
            match grab {
                Grab::New => have = true,
                Grab::Same => {}
                Grab::Gone => {
                    with(|st| {
                        st.running.remove(&source);
                        st.ended.push(source);
                    });
                    return;
                }
            }
            // Until the first picture arrives, black.
            if !have {
                bgra_to_i420(
                    &Bgra {
                        data: &[0, 0, 0, 255],
                        width: 1,
                        height: 1,
                        stride: 4,
                    },
                    size,
                    &mut i420,
                );
                have = true;
            }
            let _ = ring.push(begin.elapsed(), interval, &i420);
            n = n.saturating_add(1);
            let next = begin + interval * n;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                // Behind (a slow grab): start the schedule again.
                n = ((now - begin).as_secs_f64() / interval.as_secs_f64()) as u32;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = started.send(Err("screen capture is not supported here".into()));
    }
}

/// Stops capture `source`.
pub(crate) fn stop(source: u64) {
    if let Some(r) = with(|st| st.running.remove(&source)) {
        r.stop.store(true, Ordering::Release);
    }
}

/// Captures whose surface went away since the last call.
pub(crate) fn take_ended() -> Vec<u64> {
    with(|st| std::mem::take(&mut st.ended))
}

/// Stops every capture (browser exit).
pub(crate) fn shutdown() {
    let all: Vec<Running> = with(|st| st.running.drain().map(|(_, r)| r).collect());
    for r in all {
        r.stop.store(true, Ordering::Release);
    }
}

/// The surface a picker without UI (`--use-fake-ui-for-media-stream`,
/// out-of-process frames with a granted request) selects: the first the
/// picker would offer.
pub(crate) fn auto_pick(o: &DisplayOptions) -> Option<Surface> {
    surfaces(o).into_iter().next()
}

/// The "not supported" answer of platforms without a grabber.
pub(crate) fn unsupported() -> CaptureError {
    CaptureError::new(
        "NotSupportedError",
        "Screen capture is not supported on this platform yet",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(kind: DisplaySurface, own: bool) -> Surface {
        Surface {
            surface: kind,
            handle: 1,
            label: String::new(),
            size: (100, 100),
            pixel_ratio: 1.0,
            own,
            primary: false,
        }
    }

    #[test]
    fn picker_lists_follow_the_options() {
        let all = vec![
            surface(DisplaySurface::Monitor, false),
            surface(DisplaySurface::Window, true),
            surface(DisplaySurface::Window, false),
        ];
        let o = DisplayOptions::default();
        assert_eq!(filter(all.clone(), &o).len(), 3);
        let o = DisplayOptions {
            exclude_monitors: true,
            exclude_self: true,
            ..DisplayOptions::default()
        };
        let f = filter(all.clone(), &o);
        assert_eq!(f.len(), 1);
        assert!(!f[0].own && f[0].surface == DisplaySurface::Window);
        let o = DisplayOptions {
            surface: Some(DisplaySurface::Window),
            ..DisplayOptions::default()
        };
        assert_eq!(filter(all, &o)[0].surface, DisplaySurface::Window);
    }
}
