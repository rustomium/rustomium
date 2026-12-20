//! Camera and microphone capture (WebRTC v3, docs/design-webrtc.md §13),
//! and the shared parts of screen capture ([`display`]).
//!
//! - [`ToCapture`] / [`FromCapture`]: the browser's link to the **capture
//!   process** (`--process-type=capture`, one per browser, the only
//!   process that opens devices; [`capture_process_main`]).
//! - [`broker::CaptureBroker`]: the browser's side: starts the capture
//!   process, lists devices, opens sessions and creates their rings.
//! - [`hub`]: the media process's side: reads a granted source's ring and
//!   hands its frames to the local players (`<video srcObject>` preview)
//!   and the senders (encoders).
//! - [`fake`]: synthetic devices ("fake_device_0" camera, "Fake Default
//!   Audio Input" tone), selected by Chrome's
//!   `--use-fake-device-for-media-stream` or `RUSTOMIUM_FAKE_MEDIA=1`.
//!
//! Frames go from the capture process to the media process through
//! shared-memory rings the browser creates (the `VID1` video ring, I420,
//! and the `PCM1` ring, 48 kHz mono), never through the renderer.

pub mod broker;
mod camera;
pub mod display;
pub mod fake;
pub mod hub;
mod mic;
mod os;
mod process;
pub mod request;

pub use process::capture_process_main;

use rustomium_ipc::os::TransferToken;
use rustomium_ipc::{Validate, ValidationError};
use serde::{Deserialize, Serialize};

/// The `--process-type` of the capture process (a
/// `ProcessKind::Utility` at `Level::Device`).
pub const CAPTURE_PROCESS_TYPE: &str = "capture";

/// Chrome's switch for synthetic devices.
pub const FAKE_DEVICE_SWITCH: &str = "--use-fake-device-for-media-stream";
/// Chrome's switch that answers permission prompts without showing them
/// (`=deny` denies).
pub const FAKE_UI_SWITCH: &str = "--use-fake-ui-for-media-stream";
/// Environment variable equivalent of [`FAKE_DEVICE_SWITCH`] (`1`).
pub const FAKE_DEVICE_ENV: &str = "RUSTOMIUM_FAKE_MEDIA";
/// Environment variable equivalent of [`FAKE_UI_SWITCH`] (`allow`/`deny`).
pub const FAKE_UI_ENV: &str = "RUSTOMIUM_FAKE_MEDIA_UI";

/// Whether synthetic devices replace the real ones (the switch or the
/// environment variable).
pub fn fake_devices_requested(args: &[String]) -> bool {
    args.iter().any(|a| a == FAKE_DEVICE_SWITCH)
        || std::env::var(FAKE_DEVICE_ENV).is_ok_and(|v| v == "1" || v == "true")
}

/// The automatic answer to permission prompts, if any: `Some(true)`
/// allow, `Some(false)` deny.
pub fn fake_ui_answer(args: &[String]) -> Option<bool> {
    for a in args {
        if a == FAKE_UI_SWITCH {
            return Some(true);
        }
        if let Some(v) = a
            .strip_prefix(FAKE_UI_SWITCH)
            .and_then(|v| v.strip_prefix('='))
        {
            return Some(v != "deny");
        }
    }
    match std::env::var(FAKE_UI_ENV).ok()?.as_str() {
        "allow" | "1" | "true" => Some(true),
        "deny" => Some(false),
        _ => None,
    }
}

/// Most devices a list may hold.
pub const MAX_DEVICES: usize = 64;
/// Most capture modes of one device.
pub const MAX_MODES: usize = 128;
/// Longest device id or label.
pub const MAX_DEVICE_TEXT: usize = 512;
/// Largest capture size (both sides).
pub const MAX_CAPTURE_SIDE: u32 = 4096;
/// Highest capture frame rate.
pub const MAX_FPS: u32 = 240;
/// The sample rate of captured audio (resampled to it in the capture
/// process).
pub const CAPTURE_RATE: u32 = 48_000;
/// Slots of a capture video ring.
pub const CAPTURE_SLOTS: u32 = 4;
/// Seconds a capture PCM ring holds.
pub const CAPTURE_PCM_SECONDS: f64 = 0.5;

/// A camera or a microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceKind {
    /// `audioinput`.
    AudioInput,
    /// `videoinput`.
    VideoInput,
}

impl DeviceKind {
    /// The `MediaDeviceKind` keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::AudioInput => "audioinput",
            DeviceKind::VideoInput => "videoinput",
        }
    }
}

/// A capture mode of a camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoMode {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// Frames per second.
    pub fps: u32,
}

impl VideoMode {
    fn valid(&self) -> bool {
        (1..=MAX_CAPTURE_SIDE).contains(&self.width)
            && (1..=MAX_CAPTURE_SIDE).contains(&self.height)
            && (1..=MAX_FPS).contains(&self.fps)
    }
}

/// A device as the capture process reports it (raw OS ids: the browser
/// hashes them per origin before a page sees them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Camera or microphone.
    pub kind: DeviceKind,
    /// The OS's id (stable across sessions).
    pub id: String,
    /// The user-visible name.
    pub label: String,
    /// Devices of one physical product share it (raw; hashed like ids).
    pub group: String,
    /// A camera's native modes.
    pub modes: Vec<VideoMode>,
    /// The system's default device of its kind.
    pub default: bool,
}

/// What an opened session delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSettings {
    /// Video: frame size (0 for audio).
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// Video: frames per second (0 for audio).
    pub fps: u32,
    /// Audio: sample rate (0 for video).
    pub sample_rate: u32,
    /// Audio: channels (0 for video).
    pub channels: u8,
    /// Video: the device's largest width (`getCapabilities()`).
    pub max_width: u32,
    /// Video: its largest height.
    pub max_height: u32,
    /// Video: its highest frame rate.
    pub max_fps: u32,
}

/// The geometry of a capture ring, as the browser created it (the media
/// process opens its reader with it, never trusting the ring's header).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceRing {
    /// A `VID1` ring of I420 frames.
    Video {
        /// Slots.
        slots: u32,
        /// Data bytes per slot.
        slot_size: u64,
    },
    /// A `PCM1` ring.
    Audio {
        /// Frames per second.
        sample_rate: u32,
        /// Channels.
        channels: u32,
        /// Capacity in frames.
        capacity: u32,
    },
}

/// Messages from the browser to the capture process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToCapture {
    /// First message: use synthetic devices only.
    Init {
        /// Synthetic devices.
        fake: bool,
    },
    /// Report the devices ([`FromCapture::Devices`]).
    ListDevices,
    /// Open `device` for session `session` (answered with
    /// [`FromCapture::Opened`] or [`FromCapture::Failed`]); frames flow
    /// once the ring arrives ([`ToCapture::Ring`]).
    Open {
        /// The session (the browser's number).
        session: u64,
        /// Camera or microphone.
        kind: DeviceKind,
        /// The device's raw id (empty: the default device).
        device: String,
        /// The wanted mode (cameras; the closest native one is opened).
        mode: Option<VideoMode>,
    },
    /// The ring of an opened session.
    Ring {
        /// The session.
        session: u64,
        /// The ring's shared memory.
        ring: TransferToken,
    },
    /// Close a session (the device stops when no session uses it).
    Close {
        /// The session.
        session: u64,
    },
    /// Exit now.
    Shutdown,
}

/// Messages from the capture process to the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromCapture {
    /// Started.
    Ready,
    /// The devices (answer to [`ToCapture::ListDevices`]).
    Devices(Vec<DeviceInfo>),
    /// A session opened with these settings.
    Opened {
        /// The session.
        session: u64,
        /// What it delivers.
        settings: CaptureSettings,
    },
    /// A session could not open.
    Failed {
        /// The session.
        session: u64,
        /// Why (for the console).
        error: String,
    },
    /// A session's device stopped (unplugged, an error).
    Ended {
        /// The session.
        session: u64,
    },
    /// Devices were added or removed (`devicechange`).
    DevicesChanged,
}

fn check(ok: bool, reason: &str) -> Result<(), ValidationError> {
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(reason))
    }
}

impl Validate for ToCapture {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            ToCapture::Open { device, mode, .. } => {
                check(device.len() <= MAX_DEVICE_TEXT, "device id too long")?;
                check(mode.is_none_or(|m| m.valid()), "bad capture mode")
            }
            ToCapture::Init { .. }
            | ToCapture::ListDevices
            | ToCapture::Ring { .. }
            | ToCapture::Close { .. }
            | ToCapture::Shutdown => Ok(()),
        }
    }
}

impl Validate for FromCapture {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            FromCapture::Devices(list) => {
                check(list.len() <= MAX_DEVICES, "too many devices")?;
                for d in list {
                    check(
                        d.id.len() <= MAX_DEVICE_TEXT
                            && d.label.len() <= MAX_DEVICE_TEXT
                            && d.group.len() <= MAX_DEVICE_TEXT,
                        "device text too long",
                    )?;
                    check(d.modes.len() <= MAX_MODES, "too many modes")?;
                    check(d.modes.iter().all(VideoMode::valid), "bad mode")?;
                }
                Ok(())
            }
            FromCapture::Opened { settings, .. } => {
                let s = settings;
                let video = s.width > 0;
                let ok = if video {
                    s.width <= MAX_CAPTURE_SIDE
                        && (1..=MAX_CAPTURE_SIDE).contains(&s.height)
                        && (1..=MAX_FPS).contains(&s.fps)
                        && s.max_width <= MAX_CAPTURE_SIDE
                        && s.max_height <= MAX_CAPTURE_SIDE
                        && s.max_fps <= MAX_FPS
                } else {
                    s.sample_rate == CAPTURE_RATE && s.channels == 1
                };
                check(ok, "bad capture settings")
            }
            FromCapture::Failed { error, .. } => check(error.len() <= 4096, "error too long"),
            FromCapture::Ready | FromCapture::Ended { .. } | FromCapture::DevicesChanged => Ok(()),
        }
    }
}

/// A page's id for a device: `hex(HMAC-SHA-256(salt, origin | raw))`, 64
/// hex digits, as Chrome (`default` stays as it is).
pub fn device_id_for(salt: &[u8], origin: &str, raw: &str) -> String {
    if raw == "default" || raw.is_empty() {
        return raw.to_owned();
    }
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, salt);
    let mut ctx = ring::hmac::Context::with_key(&key);
    ctx.update(origin.as_bytes());
    ctx.update(b"|");
    ctx.update(raw.as_bytes());
    ctx.sign()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A random 52-bit number (exact in JavaScript): capture source ids.
pub fn random_source_id() -> u64 {
    let mut b = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    (u64::from_le_bytes(b) & ((1 << 52) - 1)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_are_per_origin() {
        let salt = b"salt";
        let a = device_id_for(salt, "https://a.example", "cam0");
        let b = device_id_for(salt, "https://b.example", "cam0");
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_eq!(a, device_id_for(salt, "https://a.example", "cam0"));
        assert_ne!(a, device_id_for(b"other", "https://a.example", "cam0"));
        assert_eq!(
            device_id_for(salt, "https://a.example", "default"),
            "default"
        );
    }

    #[test]
    fn messages_are_validated() {
        let bad = ToCapture::Open {
            session: 1,
            kind: DeviceKind::VideoInput,
            device: String::new(),
            mode: Some(VideoMode {
                width: 0,
                height: 480,
                fps: 30,
            }),
        };
        assert!(bad.validate().is_err());
        let ok = FromCapture::Opened {
            session: 1,
            settings: CaptureSettings {
                width: 640,
                height: 480,
                fps: 30,
                sample_rate: 0,
                channels: 0,
                max_width: 1920,
                max_height: 1080,
                max_fps: 30,
            },
        };
        assert!(ok.validate().is_ok());
        let audio = FromCapture::Opened {
            session: 1,
            settings: CaptureSettings {
                width: 0,
                height: 0,
                fps: 0,
                sample_rate: 44_100,
                channels: 1,
                max_width: 0,
                max_height: 0,
                max_fps: 0,
            },
        };
        assert!(audio.validate().is_err());
        assert!(random_source_id() < (1 << 52));
    }

    #[test]
    fn fake_switches() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(fake_devices_requested(&args(&[FAKE_DEVICE_SWITCH])));
        assert_eq!(fake_ui_answer(&args(&[FAKE_UI_SWITCH])), Some(true));
        assert_eq!(
            fake_ui_answer(&args(&["--use-fake-ui-for-media-stream=deny"])),
            Some(false)
        );
    }
}

/// Capture sources and senders without a media process, for embedders
/// that run pages in process with a network client of their own (the WPT
/// runner): the same hub and encoders as the media process.
#[derive(Default)]
pub struct InProcessMedia {
    hub: std::sync::Arc<hub::Hub>,
    senders: std::sync::Mutex<crate::live::send::Senders>,
    jobs: std::sync::Mutex<crate::jobs::Jobs>,
}

impl std::fmt::Debug for InProcessMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessMedia").finish_non_exhaustive()
    }
}

impl InProcessMedia {
    /// Starts reading a granted source's ring.
    pub fn add_source(&self, id: u64, ring: rustomium_ipc::os::SharedMemory, layout: SourceRing) {
        self.hub.add(id, ring, layout);
    }

    /// A source ended.
    pub fn remove_source(&self, id: u64) {
        self.hub.remove(id);
    }

    /// A sender or pushed-source command (`RendererToMedia::Send`,
    /// `StopSend`, `PushSource`, `SourceAudio`, `EndSource`); others are
    /// ignored. The senders publish through `net`.
    pub fn command(&self, msg: crate::protocol::RendererToMedia, net: &rustomium_net::NetClient) {
        let _ = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .command(msg, Some(net), &self.hub);
    }

    /// A media job's command (`RendererToMedia::Job`); `events` takes the
    /// job's events (from its thread).
    pub fn job(&self, job: u64, cmd: crate::jobs::JobCommand, events: &crate::jobs::JobEvents) {
        if cmd.validate().is_err() {
            return;
        }
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .command(job, cmd, &self.hub, events);
    }
}
