//! Screen capture (`getDisplayMedia()`, Screen Capture): what a request
//! asks beyond `getUserMedia()`'s constraints ([`DisplayOptions`]), what a
//! display track reports ([`DisplayTrack`]), the frame size and rate of a
//! capture under the page's constraints, the BGRA → I420 conversion of
//! captured pictures, and the ring a browser-side grabber writes into.
//!
//! The user picks the surface (a screen, a window, a tab) in the browser;
//! the browser's OS module grabs it and writes I420 frames into a `VID1`
//! ring like a camera's, which the renderer's media process reads, so
//! display tracks work wherever camera tracks do (`<video srcObject>`,
//! `MediaRecorder`, `RTCPeerConnection`). With synthetic devices
//! (`--use-fake-device-for-media-stream`) the capture process's fake
//! camera stands in for the surface ([`open_fake_display`]).

use std::time::Duration;

use rustomium_ipc::os::SharedMemory;
use serde::{Deserialize, Serialize};

use super::broker::CaptureBroker;
use super::request::{CaptureError, CaptureRequest, GrantedTrack, OpenedTrack, TrackConstraints};
use super::{CAPTURE_SLOTS, CaptureSettings, DeviceKind, SourceRing, VideoMode, fake};
use crate::ring::video::{self, ColorInfo, FrameInfo, PixelFormat, VideoLayout, VideoRingWriter};

/// The kind of surface captured (`DisplayCaptureSurfaceType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DisplaySurface {
    /// A screen.
    Monitor,
    /// An application window.
    Window,
    /// A browser tab.
    Browser,
}

impl DisplaySurface {
    /// The keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            DisplaySurface::Monitor => "monitor",
            DisplaySurface::Window => "window",
            DisplaySurface::Browser => "browser",
        }
    }

    /// The surface named `s`.
    pub fn parse(s: &str) -> Option<DisplaySurface> {
        match s {
            "monitor" => Some(DisplaySurface::Monitor),
            "window" => Some(DisplaySurface::Window),
            "browser" => Some(DisplaySurface::Browser),
            _ => None,
        }
    }
}

/// What a `getDisplayMedia()` request asks besides the track constraints
/// (`DisplayMediaStreamOptions` and the display constraints, normalized by
/// the renderer).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DisplayOptions {
    /// `video.displaySurface` (a preference: the picker offers it first).
    pub surface: Option<DisplaySurface>,
    /// `monitorTypeSurfaces: "exclude"`: screens are not offered.
    pub exclude_monitors: bool,
    /// `selfBrowserSurface: "exclude"`: the requesting tab is not offered.
    pub exclude_self: bool,
    /// `systemAudio: "exclude"`.
    pub exclude_system_audio: bool,
    /// `audio.suppressLocalAudioPlayback` (reported by `getSettings()`).
    pub suppress_local_audio_playback: bool,
    /// `audio.restrictOwnAudio` (reported by `getSettings()`).
    pub restrict_own_audio: bool,
}

/// What a display track reports beyond a camera's (`getSettings()`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayTrack {
    /// The kind of surface.
    pub surface: DisplaySurface,
    /// `logicalSurface`: the whole surface, not just its visible part.
    pub logical: bool,
    /// `cursor`: `always`, `motion` or `never`.
    pub cursor: String,
    /// `screenPixelRatio`: the captured surface's device pixel ratio.
    pub pixel_ratio: f64,
    /// Audio: `suppressLocalAudioPlayback`.
    pub suppress_local_audio_playback: bool,
    /// Audio: `restrictOwnAudio`.
    pub restrict_own_audio: bool,
}

/// The default frame rate of a display capture.
pub const DEFAULT_FPS: u32 = 30;
/// The highest frame rate of a display capture.
pub const MAX_DISPLAY_FPS: u32 = 60;
/// The size of the synthetic screen (any surface, with fake devices).
pub const FAKE_SCREEN: (u32, u32) = (1280, 720);

impl DisplayOptions {
    /// Bounds (the renderer's message is untrusted): nothing to bound.
    pub fn valid(&self) -> bool {
        true
    }
}

/// The frame size of a capture of a `native`-sized surface under `c`:
/// the surface's size scaled down (never up), keeping its aspect ratio,
/// to the ideal width (else height) and within the maximum width and
/// height (Chrome); `Err(constraint)` when a maximum is below one pixel
/// or under its minimum.
pub fn display_size(native: (u32, u32), c: &TrackConstraints) -> Result<(u32, u32), &'static str> {
    let (nw, nh) = (f64::from(native.0.max(1)), f64::from(native.1.max(1)));
    for (name, r) in [("width", &c.width), ("height", &c.height)] {
        if r.max.is_some_and(|m| m < 1.0) || r.min.zip(r.max).is_some_and(|(lo, hi)| lo > hi) {
            return Err(name);
        }
    }
    let mut scale: f64 = 1.0;
    let mut exact_w = None;
    let mut exact_h = None;
    if let Some(w) = c.width.ideal.filter(|w| *w >= 1.0) {
        scale = (w / nw).min(1.0);
        if w <= nw {
            exact_w = Some(w.round() as u32);
        }
    } else if let Some(h) = c.height.ideal.filter(|h| *h >= 1.0) {
        scale = (h / nh).min(1.0);
        if h <= nh {
            exact_h = Some(h.round() as u32);
        }
    }
    if let Some(m) = c.width.max
        && nw * scale > m
    {
        scale = m / nw;
        exact_w = Some(m.floor() as u32);
        exact_h = None;
    }
    if let Some(m) = c.height.max
        && nh * scale > m
    {
        scale = m / nh;
        exact_h = Some(m.floor() as u32);
        exact_w = None;
    }
    let w = exact_w
        .unwrap_or_else(|| (nw * scale).round() as u32)
        .max(1);
    let h = exact_h
        .unwrap_or_else(|| (nh * scale).round() as u32)
        .max(1);
    Ok((
        w.min(super::MAX_CAPTURE_SIDE),
        h.min(super::MAX_CAPTURE_SIDE),
    ))
}

/// The frame rate of a display capture under `c` (the ideal one, else
/// [`DEFAULT_FPS`], within the maximum); `Err("frameRate")` when the
/// maximum is below one or under the minimum.
pub fn display_fps(c: &TrackConstraints) -> Result<u32, &'static str> {
    let r = &c.frame_rate;
    if r.max.is_some_and(|m| m < 1.0) || r.min.zip(r.max).is_some_and(|(lo, hi)| lo > hi) {
        return Err("frameRate");
    }
    let mut fps = r
        .ideal
        .filter(|f| *f >= 1.0)
        .unwrap_or(f64::from(DEFAULT_FPS));
    if let Some(m) = r.max {
        fps = fps.min(m);
    }
    Ok((fps.round() as u32).clamp(1, MAX_DISPLAY_FPS))
}

/// BT.601 limited-range luma of an sRGB pixel.
fn luma(r: i32, g: i32, b: i32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
}

/// BT.601 limited-range chroma of an sRGB pixel.
fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
    (u.clamp(0, 255) as u8, v.clamp(0, 255) as u8)
}

/// A captured picture: 32-bit BGRA rows (`stride` bytes apart).
#[derive(Debug, Clone, Copy)]
pub struct Bgra<'a> {
    /// The pixels.
    pub data: &'a [u8],
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: usize,
}

/// Converts `src` to an I420 picture of `dst` (tightly packed, written to
/// `out`): scaled to fit, keeping its aspect ratio, centered on black
/// (a window that changed size keeps the track's size). Nearest-neighbor
/// sampling; each chroma sample averages its 2×2 luma sources.
pub fn bgra_to_i420(src: &Bgra<'_>, dst: (u32, u32), out: &mut Vec<u8>) {
    let (dw, dh) = (dst.0.max(1) as usize, dst.1.max(1) as usize);
    let (cw, ch) = (dw.div_ceil(2), dh.div_ceil(2));
    out.clear();
    out.resize(dw * dh, 16);
    out.resize(dw * dh + 2 * cw * ch, 128);
    let (sw, sh) = (src.width as usize, src.height as usize);
    if sw == 0 || sh == 0 || src.stride < sw * 4 || src.data.len() < src.stride * (sh - 1) + sw * 4
    {
        return;
    }
    // The fitted rectangle.
    let scale = (dw as f64 / sw as f64).min(dh as f64 / sh as f64);
    let fw = ((sw as f64 * scale).round() as usize).clamp(1, dw);
    let fh = ((sh as f64 * scale).round() as usize).clamp(1, dh);
    let (ox, oy) = ((dw - fw) / 2, (dh - fh) / 2);
    let xs: Vec<usize> = (0..fw)
        .map(|x| (((x as f64 + 0.5) * sw as f64 / fw as f64) as usize).min(sw - 1) * 4)
        .collect();
    let ys: Vec<usize> = (0..fh)
        .map(|y| (((y as f64 + 0.5) * sh as f64 / fh as f64) as usize).min(sh - 1) * src.stride)
        .collect();
    let px = |x: usize, y: usize| {
        let i = ys[y] + xs[x];
        let p = &src.data[i..i + 4];
        (i32::from(p[2]), i32::from(p[1]), i32::from(p[0]))
    };
    let (y_plane, rest) = out.split_at_mut(dw * dh);
    let (u_plane, v_plane) = rest.split_at_mut(cw * ch);
    for y in 0..fh {
        let row = &mut y_plane[(oy + y) * dw + ox..(oy + y) * dw + ox + fw];
        for (x, v) in row.iter_mut().enumerate() {
            let (r, g, b) = px(x, y);
            *v = luma(r, g, b);
        }
    }
    for cy in 0..ch {
        for cx in 0..cw {
            let mut sum = (0, 0, 0);
            let mut n = 0;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (x, y) = (cx * 2 + dx, cy * 2 + dy);
                if x < ox || y < oy || x >= ox + fw || y >= oy + fh {
                    continue;
                }
                let (r, g, b) = px(x - ox, y - oy);
                sum = (sum.0 + r, sum.1 + g, sum.2 + b);
                n += 1;
            }
            if n > 0 {
                let (u, v) = chroma(sum.0 / n, sum.1 / n, sum.2 / n);
                u_plane[cy * cw + cx] = u;
                v_plane[cy * cw + cx] = v;
            }
        }
    }
}

/// The ring of a display capture whose frames the browser writes (the
/// grabber runs in the browser, which hands [`DisplayRing::create`]'s
/// shared memory to the media process).
#[derive(Debug)]
pub struct DisplayRing {
    writer: VideoRingWriter,
    size: (u32, u32),
    frames: u64,
}

impl DisplayRing {
    /// A ring for `size` frames: the writer, the shared memory to move to
    /// the media process and its geometry.
    pub fn create(size: (u32, u32)) -> Result<(DisplayRing, SharedMemory, SourceRing), String> {
        let layout = VideoLayout::for_frames(CAPTURE_SLOTS, size.0, size.1, PixelFormat::I420)
            .map_err(|e| e.to_string())?;
        let (shm, _) = video::create(layout).map_err(|e| e.to_string())?;
        let writer = VideoRingWriter::open(shm.clone()).map_err(|e| e.to_string())?;
        let ring = SourceRing::Video {
            slots: layout.slots,
            slot_size: layout.slot_size,
        };
        Ok((
            DisplayRing {
                writer,
                size,
                frames: 0,
            },
            shm,
            ring,
        ))
    }

    /// The frame size.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Publishes an I420 picture of the ring's size taken at `pts`
    /// (shown for `duration`); `false` if the ring refused it.
    pub fn push(&mut self, pts: Duration, duration: Duration, i420: &[u8]) -> bool {
        self.frames += 1;
        let Ok(info) = FrameInfo::packed(
            self.frames,
            i64::try_from(pts.as_micros()).unwrap_or(i64::MAX),
            u32::try_from(duration.as_micros()).unwrap_or(u32::MAX),
            self.size,
            PixelFormat::I420,
            ColorInfo::default(),
        ) else {
            return false;
        };
        self.writer.push(&info, i420).is_ok()
    }
}

/// The track a display capture gives the page.
pub fn display_track(
    source: u64,
    kind: DeviceKind,
    label: &str,
    device_id: &str,
    settings: CaptureSettings,
    display: DisplayTrack,
) -> GrantedTrack {
    GrantedTrack {
        source,
        kind,
        label: label.to_owned(),
        device_id: device_id.to_owned(),
        group_id: String::new(),
        settings,
        echo_cancellation: false,
        auto_gain_control: false,
        noise_suppression: false,
        display: Some(display),
    }
}

/// The settings of a display capture of `size` at `fps` from a surface of
/// `native` size.
pub fn display_settings(size: (u32, u32), fps: u32, native: (u32, u32)) -> CaptureSettings {
    CaptureSettings {
        width: size.0,
        height: size.1,
        fps,
        sample_rate: 0,
        channels: 0,
        max_width: native.0.max(size.0),
        max_height: native.1.max(size.1),
        max_fps: MAX_DISPLAY_FPS,
    }
}

/// The label and device id of a synthetic surface.
pub fn fake_surface(surface: DisplaySurface) -> (&'static str, &'static str) {
    match surface {
        DisplaySurface::Monitor => ("Fake screen", "screen:fake:0"),
        DisplaySurface::Window => ("Fake window", "window:fake:0"),
        DisplaySurface::Browser => ("Fake tab", "web-contents-media-stream://fake:0"),
    }
}

/// The surface a synthetic picker selects for `o`: the page's
/// preference, else a screen (a window when screens are excluded).
pub fn fake_choice(o: &DisplayOptions) -> DisplaySurface {
    match o.surface {
        Some(DisplaySurface::Monitor) if o.exclude_monitors => DisplaySurface::Window,
        Some(s) => s,
        None if o.exclude_monitors => DisplaySurface::Window,
        None => DisplaySurface::Monitor,
    }
}

/// Opens a synthetic display capture of `surface` for `request` (a
/// `getDisplayMedia()` request) through the capture process's fake
/// camera (its pattern at the capture's size and rate) and, when audio
/// is asked for, its fake microphone. Sessions opened before a failure
/// are closed again.
pub fn open_fake_display(
    broker: &CaptureBroker,
    request: &CaptureRequest,
    surface: DisplaySurface,
    timeout: Duration,
) -> Result<Vec<OpenedTrack>, CaptureError> {
    let options = request.display.clone().unwrap_or_default();
    let c = request.video.clone().unwrap_or_default();
    let size = display_size(FAKE_SCREEN, &c).map_err(CaptureError::overconstrained)?;
    let fps = display_fps(&c).map_err(CaptureError::overconstrained)?;
    let (label, device_id) = fake_surface(surface);
    let info = DisplayTrack {
        surface,
        logical: true,
        cursor: "never".into(),
        pixel_ratio: 1.0,
        suppress_local_audio_playback: false,
        restrict_own_audio: false,
    };
    let mode = VideoMode {
        width: size.0,
        height: size.1,
        fps,
    };
    let opened = broker
        .open(
            DeviceKind::VideoInput,
            fake::FAKE_CAMERA,
            Some(mode),
            timeout,
        )
        .map_err(|e| {
            eprintln!("rustomium: display capture: {e}");
            CaptureError::new("NotReadableError", "Could not start video source")
        })?;
    let settings = display_settings(
        (opened.settings.width, opened.settings.height),
        opened.settings.fps,
        FAKE_SCREEN,
    );
    let video = OpenedTrack {
        track: display_track(
            super::random_source_id(),
            DeviceKind::VideoInput,
            label,
            device_id,
            settings,
            info.clone(),
        ),
        session: opened,
    };
    let mut out = vec![video];
    if request.audio.is_some() {
        let audio = broker.open(DeviceKind::AudioInput, fake::FAKE_MICROPHONE, None, timeout);
        match audio {
            Ok(a) => {
                let track = display_track(
                    super::random_source_id(),
                    DeviceKind::AudioInput,
                    if surface == DisplaySurface::Browser {
                        "Tab audio"
                    } else {
                        "System audio"
                    },
                    "default",
                    a.settings,
                    DisplayTrack {
                        suppress_local_audio_playback: options.suppress_local_audio_playback,
                        restrict_own_audio: options.restrict_own_audio,
                        ..info
                    },
                );
                out.push(OpenedTrack { track, session: a });
            }
            // Audio is optional: the video track alone is an answer.
            Err(e) => eprintln!("rustomium: display capture audio: {e}"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::request::Range;
    use super::*;

    fn with(width: Range, height: Range) -> TrackConstraints {
        TrackConstraints {
            width,
            height,
            ..TrackConstraints::default()
        }
    }

    fn ideal(v: f64) -> Range {
        Range {
            ideal: Some(v),
            ..Range::default()
        }
    }

    fn max(v: f64) -> Range {
        Range {
            max: Some(v),
            ..Range::default()
        }
    }

    #[test]
    fn sizes_downscale_precisely() {
        let native = (1280, 720);
        let none = Range::default();
        assert_eq!(display_size(native, &with(none, none)), Ok((1280, 720)));
        assert_eq!(
            display_size(native, &with(ideal(160.0), none)),
            Ok((160, 90))
        );
        assert_eq!(
            display_size(native, &with(none, ideal(120.0))),
            Ok((213, 120))
        );
        assert_eq!(
            display_size(native, &with(ideal(158.0), none)).unwrap().0,
            158
        );
        // Never scaled up.
        assert_eq!(
            display_size(native, &with(ideal(4000.0), none)),
            Ok((1280, 720))
        );
        // Maximums.
        let (w, h) = display_size(native, &with(max(360.0), max(240.0))).unwrap();
        assert!(w <= 360 && h <= 240, "{w}x{h}");
        assert_eq!(display_size(native, &with(max(0.0), none)), Err("width"));
        assert_eq!(display_size(native, &with(none, max(-1.0))), Err("height"));
        let bad = Range {
            min: Some(100.0),
            max: Some(10.0),
            ..Range::default()
        };
        assert_eq!(display_size(native, &with(bad, none)), Err("width"));
    }

    #[test]
    fn frame_rates() {
        let mut c = TrackConstraints::default();
        assert_eq!(display_fps(&c), Ok(DEFAULT_FPS));
        c.frame_rate = ideal(5.0);
        assert_eq!(display_fps(&c), Ok(5));
        c.frame_rate = max(4.0);
        assert_eq!(display_fps(&c), Ok(4));
        c.frame_rate = max(0.0);
        assert_eq!(display_fps(&c), Err("frameRate"));
    }

    #[test]
    fn bgra_converts_and_letterboxes() {
        // 4×2 pure red picture into an 8×8 frame: a centered 8×4 band.
        let data: Vec<u8> = [0u8, 0, 255, 255].repeat(8);
        let src = Bgra {
            data: &data,
            width: 4,
            height: 2,
            stride: 16,
        };
        let mut out = Vec::new();
        bgra_to_i420(&src, (8, 8), &mut out);
        assert_eq!(out.len(), 64 + 2 * 16);
        // Black bars above and below, red (Y 82) in the band.
        assert_eq!(out[0], 16);
        assert_eq!(out[2 * 8], 82);
        assert_eq!(out[5 * 8 + 7], 82);
        assert_eq!(out[6 * 8], 16);
        let (u, v) = (&out[64..80], &out[80..]);
        assert_eq!((u[0], v[0]), (128, 128));
        assert_eq!((u[4], v[4]), (90, 240));
    }

    #[test]
    fn rings_take_frames() {
        let (mut ring, shm, layout) = DisplayRing::create((64, 36)).unwrap();
        assert!(matches!(layout, SourceRing::Video { .. }));
        let frame = vec![0u8; 64 * 36 * 3 / 2];
        assert!(ring.push(Duration::ZERO, Duration::from_millis(33), &frame));
        assert!(shm.len() > frame.len());
    }

    #[test]
    fn fake_choices_follow_preferences() {
        let mut o = DisplayOptions::default();
        assert_eq!(fake_choice(&o), DisplaySurface::Monitor);
        o.exclude_monitors = true;
        assert_eq!(fake_choice(&o), DisplaySurface::Window);
        o.surface = Some(DisplaySurface::Browser);
        assert_eq!(fake_choice(&o), DisplaySurface::Browser);
        assert_eq!(
            DisplaySurface::parse("window"),
            Some(DisplaySurface::Window)
        );
    }
}
