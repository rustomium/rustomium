//! Synthetic devices for tests and automation (Chrome's
//! `--use-fake-device-for-media-stream`): a camera that draws a fixed test
//! pattern with a moving bar, and a microphone that plays a 440 Hz tone.
//!
//! The pattern is four solid quadrants (red, green, blue, grey in BT.601
//! limited range) so tests can check colours after any codec, a white bar
//! moving across the middle (motion for the encoders), and the frame
//! number as 16 black/white blocks along the top edge.

use super::{CaptureSettings, DeviceInfo, DeviceKind, VideoMode};

/// The fake camera's id and label (Chrome's).
pub const FAKE_CAMERA: &str = "fake_device_0";
/// The fake microphone's id.
pub const FAKE_MICROPHONE: &str = "fake_audio_input_1";
/// The fake microphone's label (Chrome's).
pub const FAKE_MICROPHONE_LABEL: &str = "Fake Default Audio Input";
/// The tone's frequency.
pub const TONE_HZ: f32 = 440.0;
/// The tone's amplitude (about -10.5 dBFS).
pub const TONE_AMPLITUDE: f32 = 0.3;

/// The quadrants' (Y, U, V): top left red, top right green, bottom left
/// blue, bottom right grey.
pub const QUADRANTS: [(u8, u8, u8); 4] = [
    (81, 90, 240),
    (145, 54, 34),
    (41, 240, 110),
    (180, 128, 128),
];

/// The fake camera's modes.
pub const CAMERA_MODES: [VideoMode; 4] = [
    VideoMode {
        width: 320,
        height: 240,
        fps: 30,
    },
    VideoMode {
        width: 640,
        height: 480,
        fps: 30,
    },
    VideoMode {
        width: 1280,
        height: 720,
        fps: 30,
    },
    VideoMode {
        width: 1920,
        height: 1080,
        fps: 30,
    },
];

/// The fake devices.
pub fn devices() -> Vec<DeviceInfo> {
    vec![
        DeviceInfo {
            kind: DeviceKind::AudioInput,
            id: FAKE_MICROPHONE.into(),
            label: FAKE_MICROPHONE_LABEL.into(),
            group: "fake_group_audio".into(),
            modes: Vec::new(),
            default: true,
        },
        DeviceInfo {
            kind: DeviceKind::VideoInput,
            id: FAKE_CAMERA.into(),
            label: FAKE_CAMERA.into(),
            group: "fake_group_video".into(),
            modes: CAMERA_MODES.to_vec(),
            default: true,
        },
    ]
}

/// The mode a camera opens for `wanted` among `modes`: the smallest that
/// covers the wanted size (else the largest), with the nearest frame
/// rate; `None` wanted: 640×480 at 30 (Chrome's default) or the closest.
pub fn choose_mode(modes: &[VideoMode], wanted: Option<VideoMode>) -> Option<VideoMode> {
    let want = wanted.unwrap_or(VideoMode {
        width: 640,
        height: 480,
        fps: 30,
    });
    let covers = |m: &VideoMode| m.width >= want.width && m.height >= want.height;
    let area = |m: &VideoMode| u64::from(m.width) * u64::from(m.height);
    let fps_gap = |m: &VideoMode| m.fps.abs_diff(want.fps);
    let covering = modes
        .iter()
        .filter(|m| covers(m))
        .min_by_key(|m| (area(m), fps_gap(m)));
    covering
        .or_else(|| {
            modes
                .iter()
                .max_by_key(|m| (area(m), u32::MAX - fps_gap(m)))
        })
        .copied()
}

/// The settings of a fake session.
pub fn settings(kind: DeviceKind, mode: Option<VideoMode>) -> CaptureSettings {
    match kind {
        DeviceKind::VideoInput => {
            let m = choose_mode(&CAMERA_MODES, mode).unwrap_or(CAMERA_MODES[1]);
            // Any size up to 1920x1080 is drawn as asked (Chrome's fake
            // device scales too); odd sizes are rounded down to even.
            let (w, h) = match mode {
                Some(want) if want.width <= 1920 && want.height <= 1080 => {
                    ((want.width & !1).max(2), (want.height & !1).max(2))
                }
                _ => (m.width, m.height),
            };
            CaptureSettings {
                width: w,
                height: h,
                fps: mode.map_or(30, |w| w.fps.clamp(1, 60)),
                sample_rate: 0,
                channels: 0,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            }
        }
        DeviceKind::AudioInput => CaptureSettings {
            width: 0,
            height: 0,
            fps: 0,
            sample_rate: super::CAPTURE_RATE,
            channels: 1,
            max_width: 0,
            max_height: 0,
            max_fps: 0,
        },
    }
}

/// Draws frame `n` of the pattern (I420, tightly packed).
pub fn video_frame(width: u32, height: u32, n: u64) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = vec![0u8; w * h + 2 * cw * ch];
    let quadrant = |x: usize, y: usize, xs: usize, ys: usize| {
        usize::from(x >= xs / 2) + 2 * usize::from(y >= ys / 2)
    };
    let (y_plane, rest) = out.split_at_mut(w * h);
    let (u_plane, v_plane) = rest.split_at_mut(cw * ch);
    for y in 0..h {
        for x in 0..w {
            y_plane[y * w + x] = QUADRANTS[quadrant(x, y, w, h)].0;
        }
    }
    for y in 0..ch {
        for x in 0..cw {
            let q = QUADRANTS[quadrant(x, y, cw, ch)];
            u_plane[y * cw + x] = q.1;
            v_plane[y * cw + x] = q.2;
        }
    }
    // The moving bar: an eighth of the width, an eighth of the height,
    // centred vertically, one pass every 2 s at 30 fps.
    let bar_w = (w / 8).max(2);
    let bar_h = (h / 8).max(2);
    let x0 = ((n as usize) * w.saturating_sub(bar_w) / 60) % w.saturating_sub(bar_w).max(1);
    let y0 = h / 2 - bar_h / 2;
    for y in y0..(y0 + bar_h).min(h) {
        for x in x0..(x0 + bar_w).min(w) {
            y_plane[y * w + x] = 235;
            u_plane[(y / 2) * cw + x / 2] = 128;
            v_plane[(y / 2) * cw + x / 2] = 128;
        }
    }
    // The frame number: 16 blocks along the top edge.
    let block = (w / 16).max(1);
    let rows = (h / 32).max(1);
    for bit in 0..16usize {
        let on = (n >> bit) & 1 == 1;
        for y in 0..rows.min(h) {
            for x in bit * block..((bit + 1) * block).min(w) {
                y_plane[y * w + x] = if on { 235 } else { 16 };
            }
        }
    }
    out
}

/// `n` samples of the tone starting at sample `start` (48 kHz mono).
pub fn tone(start: u64, n: usize) -> Vec<f32> {
    (0..n as u64)
        .map(|i| {
            let t = (start + i) as f64 / f64::from(super::CAPTURE_RATE);
            TONE_AMPLITUDE * (2.0 * std::f64::consts::PI * f64::from(TONE_HZ) * t).sin() as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_has_its_quadrants() {
        let (w, h) = (320, 240);
        let f = video_frame(w, h, 0);
        assert_eq!(f.len(), 320 * 240 * 3 / 2);
        let y = |x: usize, yy: usize| f[yy * 320 + x];
        assert_eq!(y(40, 60), QUADRANTS[0].0);
        assert_eq!(y(280, 60), QUADRANTS[1].0);
        assert_eq!(y(40, 200), QUADRANTS[2].0);
        assert_eq!(y(280, 200), QUADRANTS[3].0);
        // The bar moves.
        assert_ne!(video_frame(w, h, 5), video_frame(w, h, 6));
    }

    #[test]
    fn modes_are_chosen_like_a_camera() {
        let m = |width, height, fps| VideoMode { width, height, fps };
        assert_eq!(choose_mode(&CAMERA_MODES, None), Some(m(640, 480, 30)));
        assert_eq!(
            choose_mode(&CAMERA_MODES, Some(m(1000, 600, 30))),
            Some(m(1280, 720, 30))
        );
        assert_eq!(
            choose_mode(&CAMERA_MODES, Some(m(4000, 3000, 30))),
            Some(m(1920, 1080, 30))
        );
        let s = settings(DeviceKind::VideoInput, Some(m(321, 241, 15)));
        assert_eq!((s.width, s.height, s.fps), (320, 240, 15));
    }

    #[test]
    fn tone_has_its_level() {
        let t = tone(0, 48_000);
        let peak = t.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((peak - TONE_AMPLITUDE).abs() < 0.001);
    }
}
