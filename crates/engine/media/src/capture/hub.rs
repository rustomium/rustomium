//! The media process's side of capture (docs/design-webrtc.md §13.1): the
//! sources the browser granted to this process's renderer, each read from
//! its ring on a thread of its own and handed to the local players
//! (`<video srcObject>` preview) and the senders (encoders) that
//! subscribed.
//!
//! A source is known only by the id the browser gave this process
//! (`ToMedia::CaptureSource`); the renderer can name only its own sources.
//! Removing a source (track stopped, device gone) disconnects every
//! subscriber.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use rustomium_ipc::os::SharedMemory;

use super::SourceRing;
use crate::ring::pcm::{PcmFormat, PcmLayout, PcmRingReader};
use crate::ring::video::{VideoFrame, VideoLayout, VideoRingReader};

/// A frame of a local source.
#[derive(Debug, Clone)]
pub enum LocalFrame {
    /// A camera picture (I420; validated when it left the ring).
    Video(Arc<VideoFrame>),
    /// Microphone samples (48 kHz mono) and the index of the first one.
    Audio(Arc<[f32]>, u64),
}

/// Frames a slow subscriber may fall behind before frames are dropped.
const VIDEO_QUEUE: usize = 4;
/// 10 ms chunks a slow subscriber may fall behind.
const AUDIO_QUEUE: usize = 50;

struct Source {
    video: bool,
    subscribers: Mutex<Vec<mpsc::SyncSender<LocalFrame>>>,
    stop: AtomicBool,
}

impl Source {
    fn subscribers(&self) -> MutexGuard<'_, Vec<mpsc::SyncSender<LocalFrame>>> {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn broadcast(&self, f: &LocalFrame) {
        self.subscribers().retain(|s| match s.try_send(f.clone()) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        });
    }
}

/// The sources of one media process.
#[derive(Default)]
pub struct Hub {
    sources: Mutex<HashMap<u64, Arc<Source>>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("sources", &self.lock().len())
            .finish()
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Arc<Source>>> {
        self.sources.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts reading source `id` from its ring (replacing an earlier ring
    /// of the same id).
    pub fn add(&self, id: u64, ring: SharedMemory, layout: SourceRing) {
        self.remove(id);
        let source = Arc::new(Source {
            video: matches!(layout, SourceRing::Video { .. }),
            subscribers: Mutex::default(),
            stop: AtomicBool::new(false),
        });
        let started = match layout {
            SourceRing::Video { slots, slot_size } => VideoLayout::new(slots, slot_size)
                .ok()
                .and_then(|l| VideoRingReader::new(ring, l).ok())
                .map(|r| spawn_video(source.clone(), r)),
            SourceRing::Audio {
                sample_rate,
                channels,
                capacity,
            } => PcmLayout::new(
                PcmFormat {
                    sample_rate,
                    channels,
                },
                capacity,
            )
            .ok()
            .and_then(|l| PcmRingReader::new(ring, l).ok())
            .map(|r| spawn_audio(source.clone(), r)),
        };
        if started.is_some() {
            self.lock().insert(id, source);
        }
    }

    /// Stops source `id`: its subscribers see their channel close.
    pub fn remove(&self, id: u64) {
        if let Some(s) = self.lock().remove(&id) {
            s.stop.store(true, Ordering::Release);
            s.subscribers().clear();
        }
    }

    /// Subscribes to source `id`: `None` if this process has no such
    /// source (a renderer naming another's source gets nothing).
    pub fn subscribe(&self, id: u64) -> Option<mpsc::Receiver<LocalFrame>> {
        let s = self.lock().get(&id)?.clone();
        let (tx, rx) = mpsc::sync_channel(if s.video { VIDEO_QUEUE } else { AUDIO_QUEUE });
        s.subscribers().push(tx);
        Some(rx)
    }

    /// Whether source `id` exists and is a camera (`Some(true)`) or a
    /// microphone.
    pub fn is_video(&self, id: u64) -> Option<bool> {
        self.lock().get(&id).map(|s| s.video)
    }

    /// Sources.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Stops every source.
    pub fn clear(&self) {
        let ids: Vec<u64> = self.lock().keys().copied().collect();
        for id in ids {
            self.remove(id);
        }
    }
}

fn spawn_video(source: Arc<Source>, mut reader: VideoRingReader) {
    let _ = std::thread::Builder::new()
        .name("rustomium-media-capture-video".into())
        .spawn(move || {
            while !source.stop.load(Ordering::Acquire) {
                if let Some(f) = reader.newest() {
                    source.broadcast(&LocalFrame::Video(Arc::new(f)));
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        });
}

fn spawn_audio(source: Arc<Source>, mut reader: PcmRingReader) {
    let _ = std::thread::Builder::new()
        .name("rustomium-media-capture-audio".into())
        .spawn(move || {
            let mut buf = vec![0f32; 4800];
            let mut index = 0u64;
            while !source.stop.load(Ordering::Acquire) {
                // Always drained, so nothing old waits in the ring.
                loop {
                    let n = reader.read(&mut buf);
                    if n == 0 {
                        break;
                    }
                    source.broadcast(&LocalFrame::Audio(Arc::from(&buf[..n]), index));
                    index += n as u64;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
}
