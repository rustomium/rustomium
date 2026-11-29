//! Local tracks in a live load (WebRTC v3): `<video srcObject>` with a
//! camera or microphone the browser granted (the preview). Frames come
//! from this process's capture hub, raw (I420 pictures, 48 kHz mono PCM):
//! nothing to decode, no jitter buffer; pictures show as they arrive and
//! audio is kept just ahead of the device (latency over smoothness, as
//! Chrome's local audio rendering).

use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::av::{Frame, VideoOut};
use crate::capture::hub::LocalFrame;
use crate::player::RingRequest;
use crate::protocol::PlayerEvent;
use crate::ring::pcm::{PcmFormat, PcmRingWriter};

use super::{In, STATS_EVERY, Shared, TIME_EVERY};

/// Audio kept in the ring ahead of the device for a local source.
const LOCAL_AHEAD: f64 = 0.03;
/// More than this queued: drop to stay live.
const LOCAL_MAX: f64 = 0.12;

/// Forwards a hub subscription into a track thread's input.
pub(super) fn forward(frames: mpsc::Receiver<LocalFrame>, tx: mpsc::Sender<In>) {
    let _ = std::thread::Builder::new()
        .name("rustomium-media-local".into())
        .spawn(move || {
            while let Ok(f) = frames.recv() {
                if tx.send(In::Local(f)).is_err() {
                    return;
                }
            }
            // The source ended.
            let _ = tx.send(In::Stop);
        });
}

pub(super) struct LocalAudio {
    shared: Arc<Shared>,
    need_ring: RingRequest,
    pub(super) enabled: bool,
    ring: Option<PcmRingWriter>,
    requested: bool,
    applied: Option<(f32, bool)>,
    last_time: Instant,
}

const FORMAT: PcmFormat = PcmFormat {
    sample_rate: crate::capture::CAPTURE_RATE,
    channels: 1,
};

impl LocalAudio {
    pub(super) fn new(shared: Arc<Shared>, need_ring: RingRequest, enabled: bool) -> LocalAudio {
        LocalAudio {
            shared,
            need_ring,
            enabled,
            ring: None,
            requested: false,
            applied: None,
            last_time: Instant::now(),
        }
    }

    pub(super) fn run(mut self, rx: &mpsc::Receiver<In>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(In::Local(LocalFrame::Audio(pcm, _))) => self.write(&pcm),
                Ok(In::Ring(r)) => {
                    if r.layout().format == FORMAT {
                        self.ring = Some(r);
                        self.applied = None;
                    }
                }
                Ok(In::Enabled(e)) => {
                    self.enabled = e;
                    self.applied = None;
                }
                Ok(In::Local(_) | In::Frame(..) | In::Wake)
                | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(In::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.apply();
            self.periodic();
        }
        if let Some(r) = &mut self.ring {
            r.set_hold(true);
            r.discard_queued();
        }
    }

    fn apply(&mut self) {
        if self.ring.is_none() {
            if !self.requested {
                self.requested = true;
                (self.need_ring)(FORMAT);
            }
            return;
        }
        let (playing, gain) = {
            let st = self.shared.lock();
            (st.playing, st.gain)
        };
        let want = (if self.enabled { gain } else { 0.0 }, !playing);
        if self.applied != Some(want)
            && let Some(r) = &mut self.ring
        {
            self.applied = Some(want);
            r.set_gain(want.0);
            r.set_hold(want.1);
            if want.1 {
                r.discard_queued();
            }
        }
    }

    fn write(&mut self, pcm: &[f32]) {
        self.apply();
        let playing = self.shared.lock().playing;
        let Some(ring) = &mut self.ring else { return };
        if !playing {
            return;
        }
        let rate = f64::from(FORMAT.sample_rate);
        let ahead = (ring.written() - ring.consumed()) as f64 / rate;
        if ahead > LOCAL_MAX {
            // The device fell behind (or just started): catch up.
            ring.discard_queued();
        }
        let ahead = (ring.written() - ring.consumed()) as f64 / rate;
        if ahead > LOCAL_AHEAD + pcm.len() as f64 / rate {
            return;
        }
        ring.write(pcm);
        let first = {
            let mut st = self.shared.lock();
            let f = !st.audio_started;
            st.audio_started = true;
            f
        };
        if first {
            self.shared.maybe_ready();
        }
    }

    fn periodic(&mut self) {
        if self.last_time.elapsed() < TIME_EVERY {
            return;
        }
        self.last_time = Instant::now();
        let t = {
            let st = self.shared.lock();
            (!st.has_video && st.ready && st.playing).then(|| Shared::current_time(&st))
        };
        if let Some(t) = t {
            self.shared.emit(PlayerEvent::Time {
                seconds: t,
                advancing: true,
            });
        }
    }
}

pub(super) struct LocalVideo {
    shared: Arc<Shared>,
    out: Arc<Mutex<VideoOut>>,
    pub(super) enabled: bool,
    last_time: Instant,
    last_stats: Instant,
    frames: u64,
}

impl LocalVideo {
    pub(super) fn new(shared: Arc<Shared>, out: Arc<Mutex<VideoOut>>, enabled: bool) -> LocalVideo {
        LocalVideo {
            shared,
            out,
            enabled,
            last_time: Instant::now(),
            last_stats: Instant::now(),
            frames: 0,
        }
    }

    pub(super) fn run(mut self, rx: &mpsc::Receiver<In>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(In::Local(LocalFrame::Video(f))) => self.present(&f),
                Ok(In::Enabled(e)) => self.enabled = e,
                Ok(In::Local(_) | In::Frame(..) | In::Ring(_) | In::Wake)
                | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(In::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.periodic();
        }
    }

    fn present(&mut self, f: &crate::ring::video::VideoFrame) {
        let (playing, visible, first) = {
            let st = self.shared.lock();
            (st.playing, st.visible, st.video_size.is_none())
        };
        // A paused element keeps its last picture; a hidden page shows
        // none (the first picture always shows: metadata).
        if (!playing || !visible) && !first {
            return;
        }
        let info = f.info;
        let size = (info.width, info.height);
        let mut data = f.data.clone();
        if !self.enabled {
            let len = data.len();
            let y = ((info.width * info.height) as usize).min(len);
            data[..y].fill(16);
            data[y..].fill(128);
        }
        self.frames += 1;
        let frame = Frame {
            epoch: 0,
            pts: info.pts_us as f64 / 1e6,
            duration: f64::from(info.duration_us) / 1e6,
            size,
            display: size,
            format: info.format,
            color: info.color,
            data,
        };
        self.out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .present(frame);
        let changed = {
            let mut st = self.shared.lock();
            let old = st.video_size.replace(size);
            st.quality = (self.frames, 0);
            (old != Some(size) && st.ready).then_some(size)
        };
        if let Some((width, height)) = changed {
            self.shared.emit(PlayerEvent::VideoSize { width, height });
        } else if first {
            self.shared.maybe_ready();
        }
    }

    fn periodic(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_stats) >= STATS_EVERY {
            self.last_stats = now;
        }
        if now.duration_since(self.last_time) >= TIME_EVERY {
            self.last_time = now;
            let t = {
                let st = self.shared.lock();
                (st.ready && st.playing).then(|| (Shared::current_time(&st), st.quality))
            };
            if let Some((t, (total, dropped))) = t {
                self.shared.emit(PlayerEvent::Time {
                    seconds: t,
                    advancing: true,
                });
                self.shared.emit(PlayerEvent::Quality { total, dropped });
            }
        }
    }
}
