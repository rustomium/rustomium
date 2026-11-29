//! The browser's side of capture (docs/design-webrtc.md §13.1): starts the
//! capture process on first use, lists its devices, opens sessions and
//! creates each session's ring. The caller (the browser's permission
//! logic, or a test harness) decides *whether* a page may capture; the
//! broker only does it, and hands the ring to the renderer's media process
//! through [`crate::MediaHost::add_capture_source`].
//!
//! Calls that wait for the capture process ([`CaptureBroker::devices`],
//! [`CaptureBroker::open`]) block with a timeout: the browser calls them
//! off its UI thread.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{SharedMemory, Transferer};
use rustomium_ipc::{ChildProcess, LaunchError, Receiver, RecvError, Sender, Validate};

use super::{
    CAPTURE_PCM_SECONDS, CAPTURE_RATE, CAPTURE_SLOTS, CaptureSettings, DeviceInfo, DeviceKind,
    FromCapture, SourceRing, ToCapture, VideoMode,
};
use crate::ring::pcm::{self, PcmFormat, PcmLayout};
use crate::ring::video::{self, PixelFormat, VideoLayout};

/// Starts the capture process (`--process-type=capture`, or a thread).
pub type LaunchCapture =
    Arc<dyn Fn() -> Result<ChildProcess<ToCapture, FromCapture>, LaunchError> + Send + Sync>;

/// A session the capture process opened.
#[derive(Debug)]
pub struct Opened {
    /// The session.
    pub session: u64,
    /// Camera or microphone.
    pub kind: DeviceKind,
    /// The device's raw id.
    pub device: String,
    /// What it delivers.
    pub settings: CaptureSettings,
    /// The ring the frames arrive in (to move to the media process).
    pub ring: SharedMemory,
    /// The ring's geometry.
    pub layout: SourceRing,
}

struct Running {
    sender: Sender<ToCapture>,
    transferer: Transferer,
    child: ChildProcess<ToCapture, FromCapture>,
    generation: u64,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    generation: u64,
    devices: Option<Vec<DeviceInfo>>,
    /// Answers to `Open`: session → result.
    answers: HashMap<u64, Result<CaptureSettings, String>>,
    sessions: HashSet<u64>,
    ended: Vec<u64>,
    devices_changed: bool,
    next_session: u64,
    idle_since: Option<Instant>,
    closed: bool,
}

struct Shared {
    launch: LaunchCapture,
    fake: bool,
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The capture process's broker (one per browser).
#[derive(Clone)]
pub struct CaptureBroker {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for CaptureBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureBroker")
            .field("fake", &self.shared.fake)
            .finish_non_exhaustive()
    }
}

/// The capture process exits after this long without sessions.
pub const IDLE_EXIT: Duration = Duration::from_secs(30);

impl CaptureBroker {
    /// A broker that starts the capture process with `launch` when first
    /// needed; `fake`: synthetic devices only.
    pub fn new(launch: LaunchCapture, fake: bool) -> CaptureBroker {
        CaptureBroker {
            shared: Arc::new(Shared {
                launch,
                fake,
                state: Mutex::default(),
                cv: Condvar::new(),
            }),
        }
    }

    /// Whether the devices are synthetic.
    pub fn is_fake(&self) -> bool {
        self.shared.fake
    }

    fn ensure(&self, st: &mut State) -> Result<(), String> {
        if st.closed {
            return Err("capture is shut down".into());
        }
        if st.running.is_some() {
            return Ok(());
        }
        let mut child = (self.shared.launch)().map_err(|e| e.to_string())?;
        let sender = child.endpoint.sender.clone();
        sender
            .send(ToCapture::Init {
                fake: self.shared.fake,
            })
            .map_err(|_| "the capture process exited".to_owned())?;
        st.generation += 1;
        let generation = st.generation;
        let (_, dummy) = rustomium_ipc::channel(rustomium_ipc::Transport::InProcess);
        let receiver = std::mem::replace(&mut child.endpoint.receiver, dummy);
        let weak = Arc::downgrade(&self.shared);
        std::thread::Builder::new()
            .name("rustomium-capture-pump".into())
            .spawn(move || pump(&receiver, &weak, generation))
            .map_err(|e| e.to_string())?;
        st.running = Some(Running {
            sender,
            transferer: child.transferer().clone(),
            child,
            generation,
        });
        st.devices = None;
        Ok(())
    }

    /// The devices (raw ids), asking the capture process if the list is
    /// not known; empty if it does not answer within `timeout`.
    pub fn devices(&self, timeout: Duration) -> Vec<DeviceInfo> {
        let mut st = self.shared.lock();
        if let Some(d) = &st.devices
            && !st.devices_changed
        {
            return d.clone();
        }
        if self.ensure(&mut st).is_err() {
            return Vec::new();
        }
        st.devices = None;
        st.devices_changed = false;
        if let Some(r) = &st.running {
            let _ = r.sender.send(ToCapture::ListDevices);
        }
        let deadline = Instant::now() + timeout;
        while st.devices.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Vec::new();
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        st.devices.clone().unwrap_or_default()
    }

    /// Opens `device` (raw id; empty: the default of `kind`) and creates
    /// its ring; waits up to `timeout` for the device.
    pub fn open(
        &self,
        kind: DeviceKind,
        device: &str,
        mode: Option<VideoMode>,
        timeout: Duration,
    ) -> Result<Opened, String> {
        let mut st = self.shared.lock();
        self.ensure(&mut st)?;
        st.next_session += 1;
        let session = st.next_session;
        let generation = st.running.as_ref().map_or(0, |r| r.generation);
        st.running
            .as_ref()
            .ok_or("capture is not running")?
            .sender
            .send(ToCapture::Open {
                session,
                kind,
                device: device.to_owned(),
                mode,
            })
            .map_err(|_| "the capture process exited".to_owned())?;
        let deadline = Instant::now() + timeout;
        let settings = loop {
            if let Some(r) = st.answers.remove(&session) {
                break r?;
            }
            if st
                .running
                .as_ref()
                .is_none_or(|r| r.generation != generation)
            {
                return Err("the capture process exited".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(r) = &st.running {
                    let _ = r.sender.send(ToCapture::Close { session });
                }
                return Err("the device did not start in time".into());
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        let (ring, layout) = make_ring(kind, &settings)?;
        let running = st.running.as_ref().ok_or("capture is not running")?;
        let token = running
            .transferer
            .shared_memory(&ring)
            .map_err(|e| e.to_string())?;
        running
            .sender
            .send(ToCapture::Ring {
                session,
                ring: token,
            })
            .map_err(|_| "the capture process exited".to_owned())?;
        st.sessions.insert(session);
        st.idle_since = None;
        Ok(Opened {
            session,
            kind,
            device: device.to_owned(),
            settings,
            ring,
            layout,
        })
    }

    /// Closes a session (its device stops when no other session uses it).
    pub fn close(&self, session: u64) {
        let mut st = self.shared.lock();
        if st.sessions.remove(&session)
            && let Some(r) = &st.running
        {
            let _ = r.sender.send(ToCapture::Close { session });
        }
        if st.sessions.is_empty() {
            st.idle_since = Some(Instant::now());
        }
    }

    /// Sessions whose device stopped by itself since the last call.
    pub fn take_ended(&self) -> Vec<u64> {
        let mut st = self.shared.lock();
        let ended = std::mem::take(&mut st.ended);
        for s in &ended {
            st.sessions.remove(s);
        }
        ended
    }

    /// Whether devices were added or removed since the last call.
    pub fn take_devices_changed(&self) -> bool {
        let mut st = self.shared.lock();
        std::mem::take(&mut st.devices_changed)
    }

    /// Open sessions.
    pub fn sessions(&self) -> usize {
        self.shared.lock().sessions.len()
    }

    /// The capture process's OS process id (`None`: not running, or a
    /// thread).
    pub fn pid(&self) -> Option<u32> {
        self.shared.lock().running.as_ref()?.child.pid()
    }

    /// Ends the capture process once it has had no session for
    /// [`IDLE_EXIT`] (call now and then).
    pub fn tick(&self) {
        let mut st = self.shared.lock();
        if st.sessions.is_empty()
            && st.running.is_some()
            && st.idle_since.is_some_and(|t| t.elapsed() >= IDLE_EXIT)
            && let Some(r) = st.running.take()
        {
            let _ = r.sender.send(ToCapture::Shutdown);
            retire(r);
        }
    }

    /// Stops the capture process and refuses new sessions.
    pub fn shutdown(&self) {
        let mut st = self.shared.lock();
        st.closed = true;
        st.sessions.clear();
        if let Some(r) = st.running.take() {
            let _ = r.sender.send(ToCapture::Shutdown);
            retire(r);
        }
        self.shared.cv.notify_all();
    }
}

fn retire(r: Running) {
    let _ = std::thread::Builder::new()
        .name("rustomium-capture-shutdown".into())
        .spawn(move || {
            drop(r.sender);
            r.child.join();
        });
}

/// The ring of a session with `settings`.
fn make_ring(
    kind: DeviceKind,
    settings: &CaptureSettings,
) -> Result<(SharedMemory, SourceRing), String> {
    match kind {
        DeviceKind::VideoInput => {
            let layout = VideoLayout::for_frames(
                CAPTURE_SLOTS,
                settings.width,
                settings.height,
                PixelFormat::I420,
            )
            .map_err(|e| e.to_string())?;
            let (shm, _) = video::create(layout).map_err(|e| e.to_string())?;
            Ok((
                shm,
                SourceRing::Video {
                    slots: layout.slots,
                    slot_size: layout.slot_size,
                },
            ))
        }
        DeviceKind::AudioInput => {
            let format = PcmFormat {
                sample_rate: CAPTURE_RATE,
                channels: 1,
            };
            let layout =
                PcmLayout::for_duration(format, CAPTURE_PCM_SECONDS).map_err(|e| e.to_string())?;
            let (shm, _) = pcm::create(layout).map_err(|e| e.to_string())?;
            Ok((
                shm,
                SourceRing::Audio {
                    sample_rate: CAPTURE_RATE,
                    channels: 1,
                    capacity: layout.capacity,
                },
            ))
        }
    }
}

fn pump(receiver: &Receiver<FromCapture>, weak: &Weak<Shared>, generation: u64) {
    loop {
        let msg = receiver.recv();
        let Some(shared) = weak.upgrade() else { return };
        let mut st = shared.lock();
        if st
            .running
            .as_ref()
            .is_none_or(|r| r.generation != generation)
        {
            return;
        }
        match msg {
            Ok(m) if m.validate().is_ok() => match m {
                FromCapture::Ready => {}
                FromCapture::Devices(d) => st.devices = Some(d),
                FromCapture::Opened { session, settings } => {
                    st.answers.insert(session, Ok(settings));
                }
                FromCapture::Failed { session, error } => {
                    st.answers.insert(session, Err(error));
                }
                FromCapture::Ended { session } => {
                    if st.sessions.contains(&session) {
                        st.ended.push(session);
                    }
                }
                FromCapture::DevicesChanged => st.devices_changed = true,
            },
            Ok(_) | Err(RecvError::Disconnected) | Err(_) => {
                // Gone (or broken: drop it). Every open session ended.
                eprintln!("rustomium: the capture process exited");
                let sessions: Vec<u64> = st.sessions.iter().copied().collect();
                st.ended.extend(sessions);
                if let Some(r) = st.running.take() {
                    r.child.killer().kill();
                    retire(r);
                }
                shared.cv.notify_all();
                return;
            }
        }
        shared.cv.notify_all();
    }
}
