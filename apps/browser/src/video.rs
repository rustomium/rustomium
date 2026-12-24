//! The compositor's video frame store (docs/design-media.md §5.3).
//!
//! Renderers paint a `DisplayItem::Video` naming a player; the media
//! process writes each frame into the player's ring when it is due (A/V
//! sync happens there). While a page showing videos is visible the window
//! polls the rings of its players ([`poll`], at about the display rate),
//! copies the newest complete frame out (validated by the ring reader and
//! again by [`rustomium_gfx::VideoFrame::new`]) and keeps it: a paused
//! video keeps showing its last frame, a destroyed player shows nothing.
//! The window renders with [`Frames`], which hands those frames to the
//! compositor.
//!
//! Player keys are capabilities of the renderer the browser created them
//! for: a frame whose display list names another key is a protocol
//! violation ([`check_list`]). Keys are never reused, so a renderer keeps
//! its keys after the players are gone (a list in flight may still name
//! them).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_gfx::{DisplayList, VideoFrame, VideoFrames, YuvFormat, YuvPlane, YuvToRgb};
use rustomium_media::ring::convert::coefficients;
use rustomium_media::ring::video::{PixelFormat, VideoFrame as RingFrame};

/// One player's frames.
struct Player {
    renderer: u64,
    frame: Option<Arc<VideoFrame>>,
    /// Ring frame number of `frame`.
    number: Option<u64>,
    /// Frames the media process presented that were overwritten before
    /// the compositor picked them up (for `getVideoPlaybackQuality()`).
    dropped: u64,
}

#[derive(Default)]
struct Store {
    players: HashMap<u64, Player>,
    /// Keys each renderer was given (never forgotten while it lives).
    keys: HashMap<u64, HashSet<u64>>,
    next_id: u64,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut guard = STORE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(Store::default))
}

/// The browser created player `key` for renderer `renderer`.
pub(crate) fn player_created(renderer: u64, key: u64) {
    with_store(|s| {
        s.keys.entry(renderer).or_default().insert(key);
        s.players.insert(
            key,
            Player {
                renderer,
                frame: None,
                number: None,
                dropped: 0,
            },
        );
    });
}

/// Player `key` was destroyed: it shows nothing from now on.
pub(crate) fn player_destroyed(key: u64) {
    with_store(|s| s.players.remove(&key));
}

/// The media process of `renderer` ended: its players are gone (the
/// renderer keeps its keys).
pub(crate) fn media_gone(renderer: u64) {
    with_store(|s| s.players.retain(|_, p| p.renderer != renderer));
}

/// The renderer `renderer` is gone.
pub(crate) fn renderer_gone(renderer: u64) {
    crate::webgl::renderer_gone(renderer);
    with_store(|s| {
        s.players.retain(|_, p| p.renderer != renderer);
        s.keys.remove(&renderer);
    });
}

/// Checks the `Video` items of a display list from `renderer`; returns
/// their players. An error is a protocol violation (the caller terminates
/// the renderer).
pub(crate) fn check_list(renderer: u64, list: &DisplayList) -> Result<Vec<u64>, String> {
    let players = list.video_players();
    if players.is_empty() {
        return Ok(players);
    }
    with_store(|s| {
        let keys = s.keys.get(&renderer);
        let gl = rustomium_gfx::GL_SURFACE_BIT;
        match players.iter().find(|p| {
            if **p & gl != 0 {
                !crate::webgl::owned_by(**p, renderer)
            } else {
                !keys.is_some_and(|k| k.contains(p))
            }
        }) {
            Some(p) => Err(format!("display list names video player {p}, not its own")),
            None => Ok(players),
        }
    })
}

/// Whether `renderer` was given the video player `key`.
pub(crate) fn owned(renderer: u64, key: u64) -> bool {
    with_store(|s| s.keys.get(&renderer).is_some_and(|k| k.contains(&key)))
}

/// The number of the frame that player `key` shows.
pub(crate) fn frame_number(key: u64) -> Option<u64> {
    with_store(|s| s.players.get(&key)?.number)
}

/// Picks up the newest frames of `players` from their rings; returns
/// whether any changed (the window then draws again).
pub(crate) fn poll(players: &[u64]) -> bool {
    let start = std::time::Instant::now();
    // WebGL surfaces: a new present is a new frame.
    let mut gl_changed = false;
    for p in players
        .iter()
        .filter(|p| **p & rustomium_gfx::GL_SURFACE_BIT != 0)
    {
        gl_changed |= crate::webgl::changed(*p);
    }
    let changed = gl_changed
        | poll_with(players, &mut |renderer, key| {
            crate::media::newest_frame(renderer, key)
        });
    if tracing() {
        with_trace(|t| {
            t.polls += 1;
            t.poll_us += start.elapsed().as_micros() as u64;
            t.new_frames += u64::from(changed);
        });
    }
    changed
}

/// `RUSTOMIUM_TRACE_VIDEO`: a line per second about the compositor's
/// video work.
pub(crate) fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_TRACE_VIDEO").is_some())
}

#[derive(Default)]
struct Trace {
    since: Option<std::time::Instant>,
    polls: u64,
    poll_us: u64,
    new_frames: u64,
    redraws: u64,
    paint_us: u64,
    render_us: u64,
    prepare_us: u64,
    draw_us: u64,
    encodes_at_start: Option<u64>,
    encodes: u64,
}

static TRACE: Mutex<Option<Trace>> = Mutex::new(None);

fn with_trace(f: impl FnOnce(&mut Trace)) {
    let mut g = TRACE.lock().unwrap_or_else(PoisonError::into_inner);
    let t = g.get_or_insert_with(Trace::default);
    let now = std::time::Instant::now();
    let since = *t.since.get_or_insert(now);
    f(t);
    if now.duration_since(since).as_secs_f64() >= 1.0 {
        let per = |v: u64| v as f64 / 1000.0 / t.redraws.max(1) as f64;
        eprintln!(
            "rustomium: video: {} polls ({:.2} ms total), {} new frames, {} redraws: paint {:.2} ms, render {:.2} ms (prepare {:.2}, draw+present {:.2}) per redraw, {} scenes encoded",
            t.polls,
            t.poll_us as f64 / 1000.0,
            t.new_frames,
            t.redraws,
            per(t.paint_us),
            per(t.render_us),
            per(t.prepare_us),
            per(t.draw_us),
            t.encodes - t.encodes_at_start.unwrap_or(t.encodes),
        );
        *t = Trace {
            encodes_at_start: Some(t.encodes),
            encodes: t.encodes,
            since: Some(now),
            ..Trace::default()
        };
    }
}

/// Records one redraw (see [`tracing`]).
pub(crate) fn trace_redraw(
    paint_us: u64,
    render_us: u64,
    encodes: u64,
    prepare_us: u64,
    draw_us: u64,
) {
    with_trace(|t| {
        t.redraws += 1;
        t.paint_us += paint_us;
        t.render_us += render_us;
        t.prepare_us += prepare_us;
        t.draw_us += draw_us;
        t.encodes_at_start.get_or_insert(encodes);
        t.encodes = encodes;
    });
}

/// [`poll`] with `fetch(renderer, key)` reading a player's ring.
fn poll_with(players: &[u64], fetch: &mut dyn FnMut(u64, u64) -> Option<RingFrame>) -> bool {
    let mut changed = false;
    for &key in players {
        // The ring is read without the store's lock held (the media
        // hosts' lock is taken first elsewhere).
        let Some(renderer) = with_store(|s| s.players.get(&key).map(|p| p.renderer)) else {
            continue;
        };
        let Some(frame) = fetch(renderer, key) else {
            continue;
        };
        let number = frame.info.frame;
        with_store(|s| {
            let id = s.next_id;
            s.next_id += 1;
            let Some(player) = s.players.get_mut(&key) else {
                return;
            };
            match to_gfx(id, frame) {
                Ok(f) => {
                    if let Some(last) = player.number {
                        player.dropped += number.saturating_sub(last).saturating_sub(1);
                    }
                    player.number = Some(number);
                    player.frame = Some(Arc::new(f));
                    changed = true;
                }
                Err(e) => eprintln!("rustomium: video frame of player {key} dropped: {e}"),
            }
        });
    }
    changed
}

/// Frames presented but never shown, per player (for the media
/// statistics; `None`: no such player).
#[allow(dead_code)]
pub(crate) fn dropped_frames(key: u64) -> Option<u64> {
    with_store(|s| s.players.get(&key).map(|p| p.dropped))
}

/// A ring frame as the compositor takes it.
fn to_gfx(id: u64, frame: RingFrame) -> Result<VideoFrame, rustomium_gfx::GfxError> {
    let info = frame.info;
    let format = match info.format {
        PixelFormat::I420 => YuvFormat::I420,
        PixelFormat::Nv12 => YuvFormat::Nv12,
        PixelFormat::I420P10 => YuvFormat::I420P10,
        PixelFormat::P010 => YuvFormat::P010,
    };
    let c = coefficients(info.color, info.height, info.format.bit_depth());
    let planes: Vec<YuvPlane> = info
        .planes
        .iter()
        .take(info.format.planes())
        .map(|p| YuvPlane {
            offset: p.offset as usize,
            stride: p.stride as usize,
        })
        .collect();
    VideoFrame::new(
        id,
        (info.width, info.height),
        format,
        YuvToRgb {
            matrix: c.matrix,
            offset: c.offset,
        },
        &planes,
        frame.data,
    )
}

/// The frames the compositor shows (see the module documentation).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Frames;

impl VideoFrames for Frames {
    fn frame(&self, player: u64) -> Option<Arc<VideoFrame>> {
        with_store(|s| s.players.get(&player).and_then(|p| p.frame.clone()))
    }

    fn gl_surface(&self, key: u64) -> Option<rustomium_gfx::GlSurface> {
        crate::webgl::surface(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_gfx::{ImageSmoothing, Rect};
    use rustomium_media::ring::convert::frame_to_rgba;
    use rustomium_media::ring::video::{
        self, ColorInfo, ColorRange, FrameInfo, Matrix, VideoLayout, VideoRingWriter,
    };

    // Keys and renderer ids far from the live allocators'.
    const R1: u64 = 1 << 40;
    const R2: u64 = (1 << 40) + 1;

    fn list(players: &[u64]) -> DisplayList {
        let mut l = DisplayList::new();
        let r = Rect::new(0.0, 0.0, 10.0, 10.0);
        for &p in players {
            l.video(p, r, r, (16, 16), ImageSmoothing::Smooth);
        }
        let mut outer = DisplayList::new();
        outer.push_list(Arc::new(l));
        outer
    }

    #[test]
    fn display_lists_may_name_only_their_renderers_players() {
        let (a, b) = ((1 << 41) + 1, (1 << 41) + 2);
        player_created(R1, a);
        player_created(R2, b);
        assert_eq!(check_list(R1, &list(&[])), Ok(vec![]));
        assert_eq!(check_list(R1, &list(&[a])), Ok(vec![a]));
        assert!(
            check_list(R1, &list(&[a, b])).is_err(),
            "another renderer's player"
        );
        assert!(
            check_list(R1, &list(&[(1 << 41) + 99])).is_err(),
            "an unknown key"
        );
        // Destroyed (or its media process gone): still the renderer's key,
        // but it shows nothing.
        player_destroyed(a);
        assert_eq!(check_list(R1, &list(&[a])), Ok(vec![a]));
        assert!(Frames.frame(a).is_none());
        renderer_gone(R1);
        assert!(check_list(R1, &list(&[a])).is_err());
        renderer_gone(R2);
    }

    fn ring_frame(
        n: u64,
        (w, h): (u32, u32),
        format: PixelFormat,
        color: ColorInfo,
    ) -> (FrameInfo, Vec<u8>) {
        let info = FrameInfo::packed(n, 0, 33_333, (w, h), format, color).unwrap();
        // A pattern over the whole range of the samples.
        let data = (0..info.data_len as usize)
            .map(|i| ((i * 37 + n as usize * 11) % 251) as u8)
            .collect();
        (info, data)
    }

    #[test]
    fn frames_come_from_the_ring_and_stay_until_the_player_goes() {
        let (renderer, key) = (R1 + 10, (1 << 41) + 10);
        player_created(renderer, key);
        let layout = VideoLayout::for_frames(3, 32, 18, PixelFormat::Nv12).unwrap();
        let (shm, mut reader) = video::create(layout).unwrap();
        let mut writer = VideoRingWriter::open(shm).unwrap();
        let mut fetch = |r: u64, k: u64| {
            assert_eq!((r, k), (renderer, key));
            reader.newest()
        };
        assert!(!poll_with(&[key], &mut fetch), "nothing yet");
        assert!(Frames.frame(key).is_none());
        let (info, data) = ring_frame(1, (32, 18), PixelFormat::Nv12, ColorInfo::default());
        writer.push(&info, &data).unwrap();
        assert!(poll_with(&[key], &mut fetch));
        let first = Frames.frame(key).unwrap();
        assert_eq!((first.width(), first.height()), (32, 18));
        // Paused: nothing new, the frame stays.
        assert!(!poll_with(&[key], &mut fetch));
        assert_eq!(Frames.frame(key).unwrap().id(), first.id());
        // Frames 2 and 3 are overwritten before the compositor looks.
        for n in 2..=4 {
            let (info, data) = ring_frame(n, (32, 18), PixelFormat::Nv12, ColorInfo::default());
            writer.push(&info, &data).unwrap();
        }
        assert!(poll_with(&[key], &mut fetch));
        assert_ne!(Frames.frame(key).unwrap().id(), first.id());
        assert_eq!(dropped_frames(key), Some(2));
        player_destroyed(key);
        assert!(Frames.frame(key).is_none());
        renderer_gone(renderer);
    }

    /// What the UI thread pays per new frame before the GPU: copying a
    /// frame out of its ring and wrapping it (release: `cargo test
    /// --release -p rustomium --bin rustomium ring_copy_cost -- --ignored
    /// --nocapture`).
    #[test]
    #[ignore = "measurement"]
    fn ring_copy_cost() {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let layout = VideoLayout::for_frames(4, w, h, PixelFormat::Nv12).unwrap();
            let (shm, mut reader) = video::create(layout).unwrap();
            let mut writer = VideoRingWriter::open(shm).unwrap();
            let (info, data) = ring_frame(1, (w, h), PixelFormat::Nv12, ColorInfo::default());
            let n = 60u64;
            let mut copy = std::time::Duration::ZERO;
            let mut wrap = std::time::Duration::ZERO;
            for i in 0..n {
                let info = FrameInfo {
                    frame: i + 1,
                    ..info
                };
                writer.push(&info, &data).unwrap();
                let t = std::time::Instant::now();
                let f = reader.newest().unwrap();
                copy += t.elapsed();
                let t = std::time::Instant::now();
                std::hint::black_box(to_gfx(i, f).unwrap());
                wrap += t.elapsed();
            }
            eprintln!(
                "{w}x{h} NV12: ring copy {:.2} ms, wrap {:.3} ms per frame",
                copy.as_secs_f64() * 1000.0 / n as f64,
                wrap.as_secs_f64() * 1000.0 / n as f64
            );
        }
    }

    /// The compositor's converter (gfx, fixed point) matches the media
    /// crate's reference conversion.
    #[test]
    fn gfx_conversion_matches_the_media_reference() {
        let colors = [
            ColorInfo::default(),
            ColorInfo {
                matrix: Matrix::Bt709,
                range: ColorRange::Full,
                ..ColorInfo::default()
            },
            ColorInfo {
                matrix: Matrix::Bt2020Ncl,
                ..ColorInfo::default()
            },
        ];
        for format in [
            PixelFormat::I420,
            PixelFormat::Nv12,
            PixelFormat::I420P10,
            PixelFormat::P010,
        ] {
            for color in colors {
                let (info, mut data) = ring_frame(5, (34, 20), format, color);
                if format.bit_depth() > 8 {
                    // Valid 10-bit samples.
                    for (i, w) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let v = ((i * 97) % 1024) as u16;
                        let v = if format == PixelFormat::P010 {
                            v << 6
                        } else {
                            v
                        };
                        *w = v.to_le_bytes();
                    }
                }
                let frame = RingFrame { info, data };
                let (w, h, reference) = frame_to_rgba(&frame, usize::MAX).unwrap();
                let ours = to_gfx(1, frame).unwrap().to_rgba(1);
                assert_eq!((ours.width, ours.height), (w, h));
                let worst = ours
                    .data
                    .iter()
                    .zip(&reference)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap_or(0);
                assert!(worst <= 2, "{format:?} {color:?}: off by {worst}");
            }
        }
    }
}
