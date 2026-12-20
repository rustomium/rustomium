//! `getUserMedia()` requests as the browser receives them, device
//! selection under constraints, and what the page gets back (WebRTC v3,
//! docs/design-webrtc.md §13.2).
//!
//! The renderer normalizes the page's `MediaStreamConstraints` (bare
//! values become `ideal`, booleans become empty constraint sets) into a
//! [`CaptureRequest`]; the browser decides the permission, then
//! `grant` picks devices (Chrome's fitness distance, simplified),
//! opens them through the [`CaptureBroker`], checks the required
//! constraints against what opened, and hands the rings to the renderer's
//! media process. Device ids are per origin ([`super::device_id_for`]).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::broker::CaptureBroker;
use super::{CaptureSettings, DeviceInfo, DeviceKind, VideoMode, device_id_for};

/// One numeric constraint (`ConstrainULong` / `ConstrainDouble`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Range {
    /// `min`.
    pub min: Option<f64>,
    /// `max`.
    pub max: Option<f64>,
    /// `exact`.
    pub exact: Option<f64>,
    /// `ideal` (also a bare value).
    pub ideal: Option<f64>,
}

impl Range {
    fn required(&self) -> bool {
        self.min.is_some() || self.max.is_some() || self.exact.is_some()
    }

    /// Whether `v` satisfies the required parts.
    pub fn allows(&self, v: f64) -> bool {
        let eps = 1e-6;
        self.exact.is_none_or(|e| (v - e).abs() < eps)
            && self.min.is_none_or(|m| v >= m - eps)
            && self.max.is_none_or(|m| v <= m + eps)
    }

    /// The value to aim for (exact, else ideal, else min).
    pub fn target(&self) -> Option<f64> {
        self.exact.or(self.ideal).or(self.min)
    }

    fn valid(&self) -> bool {
        [self.min, self.max, self.exact, self.ideal]
            .iter()
            .flatten()
            .all(|v| v.is_finite())
    }
}

/// A string constraint (`ConstrainDOMString`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Strings {
    /// The values (`exact` or `ideal`).
    pub values: Vec<String>,
    /// Required (`exact`).
    pub exact: bool,
}

/// One track's constraints (`MediaTrackConstraints`, normalized).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackConstraints {
    /// `deviceId`.
    pub device_id: Strings,
    /// `groupId`.
    pub group_id: Strings,
    /// `width`.
    pub width: Range,
    /// `height`.
    pub height: Range,
    /// `aspectRatio`.
    pub aspect_ratio: Range,
    /// `frameRate`.
    pub frame_rate: Range,
    /// `facingMode`.
    pub facing_mode: Strings,
    /// `resizeMode`.
    pub resize_mode: Strings,
    /// `sampleRate`.
    pub sample_rate: Range,
    /// `sampleSize`.
    pub sample_size: Range,
    /// `channelCount`.
    pub channel_count: Range,
    /// `latency`.
    pub latency: Range,
    /// `echoCancellation`: (value, required).
    pub echo_cancellation: Option<(bool, bool)>,
    /// `autoGainControl`.
    pub auto_gain_control: Option<(bool, bool)>,
    /// `noiseSuppression`.
    pub noise_suppression: Option<(bool, bool)>,
}

impl TrackConstraints {
    fn valid(&self) -> bool {
        let strings = [
            &self.device_id,
            &self.group_id,
            &self.facing_mode,
            &self.resize_mode,
        ];
        strings
            .iter()
            .all(|s| s.values.len() <= 16 && s.values.iter().all(|v| v.len() <= 512))
            && [
                self.width,
                self.height,
                self.aspect_ratio,
                self.frame_rate,
                self.sample_rate,
                self.sample_size,
                self.channel_count,
                self.latency,
            ]
            .iter()
            .all(Range::valid)
    }
}

/// A `getUserMedia()` request (`None`: the kind is not asked for), or a
/// `getDisplayMedia()` one (`display` is set; `video` always is).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureRequest {
    /// `audio`.
    pub audio: Option<TrackConstraints>,
    /// `video`.
    pub video: Option<TrackConstraints>,
    /// Screen capture: the display options (`getDisplayMedia()`).
    #[serde(default)]
    pub display: Option<super::display::DisplayOptions>,
}

impl CaptureRequest {
    /// Bounds (the renderer's message is untrusted).
    pub fn valid(&self) -> bool {
        (self.audio.is_some() || self.video.is_some())
            && self.audio.as_ref().is_none_or(TrackConstraints::valid)
            && self.video.as_ref().is_none_or(TrackConstraints::valid)
            && self
                .display
                .as_ref()
                .is_none_or(|d| self.video.is_some() && d.valid())
    }

    /// Whether this is a screen capture (`getDisplayMedia()`).
    pub fn is_display(&self) -> bool {
        self.display.is_some()
    }
}

/// A track the page gets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantedTrack {
    /// The capture source (the renderer's name for it).
    pub source: u64,
    /// Camera or microphone.
    pub kind: DeviceKind,
    /// The device's label.
    pub label: String,
    /// The device's per-origin id.
    pub device_id: String,
    /// Its per-origin group id.
    pub group_id: String,
    /// What it delivers.
    pub settings: CaptureSettings,
    /// The audio processing asked for (`getSettings()` reports it).
    pub echo_cancellation: bool,
    /// See `echo_cancellation`.
    pub auto_gain_control: bool,
    /// See `echo_cancellation`.
    pub noise_suppression: bool,
    /// A screen capture's track: what it captures.
    #[serde(default)]
    pub display: Option<super::display::DisplayTrack>,
}

/// Why a request failed (`DOMException` names and Chrome's messages).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureError {
    /// `NotAllowedError`, `NotFoundError`, `NotReadableError`,
    /// `OverconstrainedError`, `AbortError`, `SecurityError`.
    pub name: String,
    /// The message.
    pub message: String,
    /// `OverconstrainedError.constraint`.
    pub constraint: String,
}

impl CaptureError {
    /// An error without a constraint.
    pub fn new(name: &str, message: &str) -> CaptureError {
        CaptureError {
            name: name.into(),
            message: message.into(),
            constraint: String::new(),
        }
    }

    /// `OverconstrainedError` for `constraint`.
    pub fn overconstrained(constraint: &str) -> CaptureError {
        CaptureError {
            name: "OverconstrainedError".into(),
            message: String::new(),
            constraint: constraint.into(),
        }
    }

    /// Chrome's denial.
    pub fn denied() -> CaptureError {
        CaptureError::new("NotAllowedError", "Permission denied")
    }

    /// Chrome's dismissal.
    pub fn dismissed() -> CaptureError {
        CaptureError::new("NotAllowedError", "Permission dismissed")
    }
}

/// A device as a page sees it (`MediaDeviceInfo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageDevice {
    /// `audioinput`, `videoinput`, `audiooutput`.
    pub kind: String,
    /// Per-origin id (empty before permission).
    pub device_id: String,
    /// Per-origin group id (empty before permission).
    pub group_id: String,
    /// Label (empty before permission).
    pub label: String,
}

/// Most devices a page is told about.
pub const MAX_PAGE_DEVICES: usize = 64;

/// `enumerateDevices()` for `origin`: every device with ids and labels
/// for the kinds `granted` names (`audio`, `video`), one blank entry per
/// other kind that has devices (Chrome).
pub fn page_devices(
    devices: &[DeviceInfo],
    salt: &[u8],
    origin: &str,
    granted_audio: bool,
    granted_video: bool,
) -> Vec<PageDevice> {
    let mut out = Vec::new();
    for (kind, granted) in [
        (DeviceKind::AudioInput, granted_audio),
        (DeviceKind::VideoInput, granted_video),
    ] {
        let mut of_kind: Vec<&DeviceInfo> = devices.iter().filter(|d| d.kind == kind).collect();
        // The default first (Chrome lists it first).
        of_kind.sort_by_key(|d| !d.default);
        if of_kind.is_empty() {
            continue;
        }
        if granted {
            for d in of_kind {
                out.push(PageDevice {
                    kind: kind.as_str().into(),
                    device_id: device_id_for(salt, origin, &d.id),
                    group_id: device_id_for(salt, origin, &format!("group:{}", d.group)),
                    label: d.label.clone(),
                });
            }
        } else {
            out.push(PageDevice {
                kind: kind.as_str().into(),
                device_id: String::new(),
                group_id: String::new(),
                label: String::new(),
            });
        }
    }
    out.truncate(MAX_PAGE_DEVICES);
    out
}

/// Picks the device for `c` among `devices` of `kind`: the one with the
/// smallest fitness distance (requested ids and groups; the default
/// first); `Err(constraint)` when a required constraint excludes all.
pub fn select_device<'a>(
    devices: &'a [DeviceInfo],
    kind: DeviceKind,
    c: &TrackConstraints,
    salt: &[u8],
    origin: &str,
) -> Result<&'a DeviceInfo, String> {
    let of_kind: Vec<&DeviceInfo> = devices.iter().filter(|d| d.kind == kind).collect();
    if of_kind.is_empty() {
        return Err(String::new());
    }
    let id_of = |d: &DeviceInfo| device_id_for(salt, origin, &d.id);
    let group_of = |d: &DeviceInfo| device_id_for(salt, origin, &format!("group:{}", d.group));
    let mut candidates: Vec<&DeviceInfo> = of_kind.clone();
    if c.device_id.exact && !c.device_id.values.is_empty() {
        candidates.retain(|d| c.device_id.values.contains(&id_of(d)));
        if candidates.is_empty() {
            return Err("deviceId".into());
        }
    }
    if c.group_id.exact && !c.group_id.values.is_empty() {
        candidates.retain(|d| c.group_id.values.contains(&group_of(d)));
        if candidates.is_empty() {
            return Err("groupId".into());
        }
    }
    if kind == DeviceKind::VideoInput && c.facing_mode.exact && !c.facing_mode.values.is_empty() {
        // No camera reports a facing mode.
        return Err("facingMode".into());
    }
    // Required sizes and rates a camera's modes cannot reach.
    if kind == DeviceKind::VideoInput {
        let fits = |d: &DeviceInfo, r: &Range, f: &dyn Fn(&VideoMode) -> f64| {
            if !r.required() {
                return true;
            }
            // Cameras whose modes are unknown (read when opened) and the
            // fake camera (any size) are not excluded here.
            if d.modes.is_empty() {
                return true;
            }
            let max = d.modes.iter().map(f).fold(0.0, f64::max);
            r.min.is_none_or(|m| m <= max + 1e-6) && r.exact.is_none_or(|e| e <= max + 1e-6)
        };
        for (name, range, f) in [
            (
                "width",
                c.width,
                (|m: &VideoMode| f64::from(m.width)) as fn(&VideoMode) -> f64,
            ),
            ("height", c.height, |m: &VideoMode| f64::from(m.height)),
            ("frameRate", c.frame_rate, |m: &VideoMode| f64::from(m.fps)),
        ] {
            candidates.retain(|d| fits(d, &range, &f));
            if candidates.is_empty() {
                return Err(name.into());
            }
        }
    }
    let score = |d: &DeviceInfo| {
        let mut s = 0u32;
        if !c.device_id.values.is_empty() && !c.device_id.values.contains(&id_of(d)) {
            s += 4;
        }
        if !c.group_id.values.is_empty() && !c.group_id.values.contains(&group_of(d)) {
            s += 2;
        }
        if !d.default {
            s += 1;
        }
        s
    };
    candidates.sort_by_key(|d| score(d));
    Ok(candidates[0])
}

/// The camera mode to open for `c` (Chrome's default 640×480 at 30 when
/// nothing is asked).
pub fn wanted_mode(c: &TrackConstraints) -> VideoMode {
    let mut w = c.width.target();
    let mut h = c.height.target();
    if let Some(ar) = c.aspect_ratio.target().filter(|a| *a > 0.0) {
        match (w, h) {
            (Some(w0), None) => h = Some(w0 / ar),
            (None, Some(h0)) => w = Some(h0 * ar),
            (None, None) => {
                h = Some(480.0);
                w = Some(480.0 * ar);
            }
            _ => {}
        }
    }
    let w = w.unwrap_or(640.0).clamp(1.0, 4096.0);
    let h = h.unwrap_or(480.0).clamp(1.0, 4096.0);
    let fps = c.frame_rate.target().unwrap_or(30.0).clamp(1.0, 240.0);
    VideoMode {
        width: w.round() as u32,
        height: h.round() as u32,
        fps: fps.round() as u32,
    }
}

/// The first required constraint `settings` violate, if any.
pub fn violated(
    c: &TrackConstraints,
    kind: DeviceKind,
    s: &CaptureSettings,
) -> Option<&'static str> {
    match kind {
        DeviceKind::VideoInput => {
            let ar = f64::from(s.width) / f64::from(s.height.max(1));
            [
                ("width", c.width.allows(f64::from(s.width))),
                ("height", c.height.allows(f64::from(s.height))),
                ("frameRate", c.frame_rate.allows(f64::from(s.fps))),
                (
                    "aspectRatio",
                    c.aspect_ratio.allows(ar) || !c.aspect_ratio.required(),
                ),
            ]
            .into_iter()
            .find(|(_, ok)| !ok)
            .map(|(n, _)| n)
        }
        DeviceKind::AudioInput => [
            ("sampleRate", c.sample_rate.allows(f64::from(s.sample_rate))),
            (
                "channelCount",
                c.channel_count.allows(f64::from(s.channels)),
            ),
            ("sampleSize", c.sample_size.allows(16.0)),
        ]
        .into_iter()
        .find(|(_, ok)| !ok)
        .map(|(n, _)| n),
    }
}

/// An opened track before the browser hands it out.
#[derive(Debug)]
pub struct OpenedTrack {
    /// What the page gets.
    pub track: GrantedTrack,
    /// The broker's session.
    pub session: super::broker::Opened,
}

/// Opens the tracks of `request` for `origin` (the decision was made):
/// devices selected under the constraints, opened through `broker`.
/// Every opened track's session is closed again when a later one fails.
pub fn open_tracks(
    broker: &CaptureBroker,
    request: &CaptureRequest,
    salt: &[u8],
    origin: &str,
    timeout: Duration,
) -> Result<Vec<OpenedTrack>, CaptureError> {
    let devices = broker.devices(timeout);
    let mut out: Vec<OpenedTrack> = Vec::new();
    let fail = |out: Vec<OpenedTrack>, e: CaptureError| {
        for t in out {
            broker.close(t.session.session);
        }
        Err(e)
    };
    for (kind, c) in [
        (DeviceKind::AudioInput, &request.audio),
        (DeviceKind::VideoInput, &request.video),
    ] {
        let Some(c) = c else { continue };
        let device = match select_device(&devices, kind, c, salt, origin) {
            Ok(d) => d.clone(),
            Err(name) if name.is_empty() => {
                return fail(
                    out,
                    CaptureError::new("NotFoundError", "Requested device not found"),
                );
            }
            Err(name) => return fail(out, CaptureError::overconstrained(&name)),
        };
        let mode = (kind == DeviceKind::VideoInput).then(|| wanted_mode(c));
        let opened = match broker.open(kind, &device.id, mode, timeout) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("rustomium: capture: {e}");
                let msg = match kind {
                    DeviceKind::VideoInput => "Could not start video source",
                    DeviceKind::AudioInput => "Could not start audio source",
                };
                return fail(out, CaptureError::new("NotReadableError", msg));
            }
        };
        if let Some(name) = violated(c, kind, &opened.settings) {
            broker.close(opened.session);
            return fail(out, CaptureError::overconstrained(name));
        }
        let flag = |v: Option<(bool, bool)>| v.is_none_or(|(b, _)| b);
        let audio = kind == DeviceKind::AudioInput;
        let track = GrantedTrack {
            source: super::random_source_id(),
            kind,
            label: device.label.clone(),
            device_id: device_id_for(salt, origin, &device.id),
            group_id: device_id_for(salt, origin, &format!("group:{}", device.group)),
            settings: opened.settings,
            echo_cancellation: audio && flag(c.echo_cancellation),
            auto_gain_control: audio && flag(c.auto_gain_control),
            noise_suppression: audio && flag(c.noise_suppression),
            display: None,
        };
        out.push(OpenedTrack {
            track,
            session: opened,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Vec<DeviceInfo> {
        super::super::fake::devices()
    }

    #[test]
    fn devices_are_selected_under_constraints() {
        let d = devices();
        let salt = b"s";
        let origin = "https://a.example";
        let any = TrackConstraints::default();
        let cam = select_device(&d, DeviceKind::VideoInput, &any, salt, origin).unwrap();
        assert_eq!(cam.id, super::super::fake::FAKE_CAMERA);
        let mut exact = TrackConstraints::default();
        exact.device_id = Strings {
            values: vec!["nope".into()],
            exact: true,
        };
        assert_eq!(
            select_device(&d, DeviceKind::VideoInput, &exact, salt, origin).unwrap_err(),
            "deviceId"
        );
        exact.device_id.values = vec![device_id_for(salt, origin, &cam.id)];
        assert!(select_device(&d, DeviceKind::VideoInput, &exact, salt, origin).is_ok());
        let huge = TrackConstraints {
            width: Range {
                min: Some(5000.0),
                ..Range::default()
            },
            ..TrackConstraints::default()
        };
        assert_eq!(
            select_device(&d, DeviceKind::VideoInput, &huge, salt, origin).unwrap_err(),
            "width"
        );
        let ar = TrackConstraints {
            aspect_ratio: Range {
                ideal: Some(16.0 / 9.0),
                ..Range::default()
            },
            ..TrackConstraints::default()
        };
        assert_eq!(
            wanted_mode(&ar),
            VideoMode {
                width: 853,
                height: 480,
                fps: 30
            }
        );
    }

    #[test]
    fn page_devices_hide_labels_without_permission() {
        let d = devices();
        let blank = page_devices(&d, b"s", "https://a.example", false, false);
        assert_eq!(blank.len(), 2);
        assert!(
            blank
                .iter()
                .all(|p| p.label.is_empty() && p.device_id.is_empty())
        );
        let full = page_devices(&d, b"s", "https://a.example", true, true);
        assert!(
            full.iter()
                .all(|p| !p.label.is_empty() && p.device_id.len() == 64)
        );
        let other = page_devices(&d, b"s", "https://b.example", true, true);
        assert_ne!(full[0].device_id, other[0].device_id);
    }
}
