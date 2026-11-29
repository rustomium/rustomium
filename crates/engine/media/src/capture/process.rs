//! The capture process (docs/design-webrtc.md §13.1): one per browser,
//! `--process-type=capture`, the only process that opens cameras and
//! microphones. It obeys the browser's [`ToCapture`] commands and writes
//! each session's frames into the ring the browser made for it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustomium_ipc::os::SharedMemory;
use rustomium_ipc::{Endpoint, RecvError, Sender, Validate};

use super::{CaptureSettings, DeviceInfo, DeviceKind, FromCapture, ToCapture, VideoMode, fake};
use crate::ring::pcm::PcmRingWriter;
use crate::ring::video::{ColorInfo, FrameInfo, PixelFormat, VideoRingWriter};

/// A source of frames for one session (a device, or a fake one).
pub(crate) trait Source: Send {
    /// Writes frames into the session's ring until `stop` is set; returns
    /// when the device stopped by itself (the session ended).
    fn run(self: Box<Self>, ring: Ring, stop: &AtomicBool);
}

/// A session's ring.
pub(crate) enum Ring {
    Video(VideoRingWriter),
    Audio(PcmRingWriter),
}

/// A session.
struct Session {
    kind: DeviceKind,
    source: Option<Box<dyn Source>>,
    stop: Arc<AtomicBool>,
}

struct Capture {
    out: Sender<FromCapture>,
    fake: bool,
    sessions: HashMap<u64, Session>,
}

impl Capture {
    fn devices(&self) -> Vec<DeviceInfo> {
        if self.fake {
            fake::devices()
        } else {
            super::os::devices()
        }
    }

    fn open(
        &mut self,
        session: u64,
        kind: DeviceKind,
        device: &str,
        mode: Option<VideoMode>,
    ) -> Result<CaptureSettings, String> {
        if self.sessions.contains_key(&session) {
            return Err("session exists".into());
        }
        let (settings, source): (CaptureSettings, Box<dyn Source>) = if self.fake {
            let known = fake::devices()
                .iter()
                .any(|d| d.kind == kind && (device.is_empty() || d.id == device));
            if !known {
                return Err(format!("no such device: {device}"));
            }
            let settings = fake::settings(kind, mode);
            let source: Box<dyn Source> = match kind {
                DeviceKind::VideoInput => Box::new(FakeCamera { settings }),
                DeviceKind::AudioInput => Box::new(FakeMicrophone),
            };
            (settings, source)
        } else {
            super::os::open(kind, device, mode)?
        };
        self.sessions.insert(
            session,
            Session {
                kind,
                source: Some(source),
                stop: Arc::new(AtomicBool::new(false)),
            },
        );
        Ok(settings)
    }

    fn ring(&mut self, session: u64, shm: SharedMemory) {
        let Some(s) = self.sessions.get_mut(&session) else {
            return;
        };
        let Some(source) = s.source.take() else {
            return;
        };
        let ring = match s.kind {
            DeviceKind::VideoInput => VideoRingWriter::open(shm).map(Ring::Video),
            DeviceKind::AudioInput => PcmRingWriter::open(shm).map(Ring::Audio),
        };
        let Ok(ring) = ring else {
            let _ = self.out.send(FromCapture::Ended { session });
            return;
        };
        let stop = s.stop.clone();
        let out = self.out.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-capture-session".into())
            .spawn(move || {
                source.run(ring, &stop);
                if !stop.load(Ordering::Acquire) {
                    let _ = out.send(FromCapture::Ended { session });
                }
            });
    }

    fn close(&mut self, session: u64) {
        if let Some(s) = self.sessions.remove(&session) {
            s.stop.store(true, Ordering::Release);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        for s in self.sessions.values() {
            s.stop.store(true, Ordering::Release);
        }
    }
}

/// Entry point of the capture process (a
/// [`ChildMain`](rustomium_ipc::ChildMain) for `ProcessKind::Utility`
/// started as `--process-type=capture`).
pub fn capture_process_main(endpoint: Endpoint<FromCapture, ToCapture>) {
    let Endpoint { sender, receiver } = endpoint;
    let mut c = Capture {
        out: sender,
        fake: true,
        sessions: HashMap::new(),
    };
    loop {
        let msg = match receiver.recv() {
            Ok(m) => m,
            Err(RecvError::Disconnected) => break,
            // The browser is trusted; undecodable bytes are ignored.
            Err(_) => continue,
        };
        if msg.validate().is_err() {
            continue;
        }
        match msg {
            ToCapture::Init { fake } => {
                c.fake = fake;
                let _ = c.out.send(FromCapture::Ready);
            }
            ToCapture::ListDevices => {
                let list = c.devices();
                let _ = c.out.send(FromCapture::Devices(list));
            }
            ToCapture::Open {
                session,
                kind,
                device,
                mode,
            } => {
                let reply = match c.open(session, kind, &device, mode) {
                    Ok(settings) => FromCapture::Opened { session, settings },
                    Err(error) => FromCapture::Failed {
                        session,
                        error: error.chars().take(1024).collect(),
                    },
                };
                let _ = c.out.send(reply);
            }
            ToCapture::Ring { session, ring } => {
                if let Ok(shm) = SharedMemory::claim(ring) {
                    c.ring(session, shm);
                }
            }
            ToCapture::Close { session } => c.close(session),
            ToCapture::Shutdown => break,
        }
    }
}

/// Sleeps until `at` in small steps, returning early when `stop` is set.
pub(crate) fn wait_until(at: Instant, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let now = Instant::now();
        if now >= at {
            return true;
        }
        std::thread::sleep((at - now).min(Duration::from_millis(20)));
    }
}

/// Writes one I420 picture into a video ring.
pub(crate) fn push_video(
    ring: &mut VideoRingWriter,
    n: u64,
    pts_us: i64,
    duration_us: u32,
    size: (u32, u32),
    data: &[u8],
) -> bool {
    let Ok(info) = FrameInfo::packed(
        n,
        pts_us,
        duration_us,
        size,
        PixelFormat::I420,
        ColorInfo::default(),
    ) else {
        return false;
    };
    ring.push(&info, data).is_ok()
}

struct FakeCamera {
    settings: CaptureSettings,
}

impl Source for FakeCamera {
    fn run(self: Box<Self>, ring: Ring, stop: &AtomicBool) {
        let Ring::Video(mut ring) = ring else { return };
        let s = self.settings;
        let interval = Duration::from_secs_f64(1.0 / f64::from(s.fps.max(1)));
        let start = Instant::now();
        let mut n = 0u64;
        loop {
            let frame = fake::video_frame(s.width, s.height, n);
            let pts = (interval.as_secs_f64() * n as f64 * 1e6) as i64;
            if !push_video(
                &mut ring,
                n + 1,
                pts,
                interval.as_micros() as u32,
                (s.width, s.height),
                &frame,
            ) {
                return;
            }
            n += 1;
            if !wait_until(start + interval.mul_f64(n as f64), stop) {
                return;
            }
        }
    }
}

struct FakeMicrophone;

impl Source for FakeMicrophone {
    fn run(self: Box<Self>, ring: Ring, stop: &AtomicBool) {
        let Ring::Audio(mut ring) = ring else { return };
        // 10 ms chunks paced by the clock; a consumer that does not keep
        // up loses the oldest audio (the ring overruns), as a device would.
        let chunk = (super::CAPTURE_RATE / 100) as usize;
        let start = Instant::now();
        let mut written = 0u64;
        loop {
            let pcm = fake::tone(written, chunk);
            ring.write(&pcm);
            written += chunk as u64;
            let due = start + Duration::from_secs_f64(written as f64 / 48_000.0);
            if !wait_until(due, stop) {
                return;
            }
        }
    }
}
