//! The browser's side of one renderer's media (docs/design-media.md §5.2):
//! [`MediaHost`] starts the renderer's media process when the renderer
//! first asks for a player, allocates [`PlayerKey`]s for that renderer
//! only, brokers the renderer ↔ media process link, gives the media
//! process its site-locked network connection, and creates the PCM and
//! frame rings its players ask for (PCM rings go to the [`AudioService`]).
//!
//! Everything a renderer or a media process says is checked: a renderer
//! naming a key the host did not create for it is a violation
//! ([`MediaHost::handle`] fails; the browser terminates the renderer), and
//! a media process naming a key that is not its own, or sending an invalid
//! message, is terminated.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{LinkEnd, Transferer};
use rustomium_ipc::{ChildProcess, LaunchError, Receiver, RecvError, Validate, ValidationError};
use rustomium_net::{NetClient, SiteLock};

use crate::audio::{AudioService, StreamId};
use crate::protocol::{
    DecoderSupport, FromMedia, MAX_PLAYERS, MediaReply, MediaRequest, PlayerKey, ToMedia,
};
use crate::ring::pcm::{self, PcmLayout};
use crate::ring::video::{self, VideoLayout, VideoRingReader};

/// Starts a media process (`--process-type=media`, or a thread in
/// single-process mode).
pub type LaunchMedia =
    Arc<dyn Fn() -> Result<ChildProcess<ToMedia, FromMedia>, LaunchError> + Send + Sync>;

/// Gives the browser's audio service (started on first use).
pub type AudioProvider = Arc<dyn Fn() -> AudioService + Send + Sync>;

/// How the host reaches the renderer it serves.
pub struct RendererPort {
    /// Moves link ends into the renderer (its process's transferer).
    pub transferer: Transferer,
    /// Sends a reply to the renderer (as `ToRenderer::Media`).
    pub deliver: Box<dyn Fn(MediaReply) + Send + Sync>,
    /// Terminates the renderer for a protocol violation the media process
    /// reported.
    pub terminate: Box<dyn Fn(String) + Send + Sync>,
}

impl std::fmt::Debug for RendererPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RendererPort")
            .field("transferer", &self.transferer)
            .finish_non_exhaustive()
    }
}

/// Settings of one host.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// The renderer's site lock (the media process gets the same).
    pub lock: SiteLock,
    /// The audio group of the renderer's streams (its tab).
    pub group: u64,
    /// The media process exits after this long without players
    /// (`Duration::ZERO`: never).
    pub idle_exit: Duration,
}

/// Seconds of audio a PCM ring holds.
const PCM_RING_SECONDS: f64 = 0.5;
/// Frames of an `AudioContext`'s ring (about 21 ms at 48 kHz: Web Audio
/// is interactive; the ring's free space paces the renderer's graph).
const WEBAUDIO_RING_FRAMES: u32 = 1024;
/// Most `AudioContext` outputs per renderer.
const MAX_AUDIO_OUTPUTS: usize = 32;
/// Slots of a frame ring.
const VIDEO_SLOTS: u32 = 4;

/// Keys are unique in the browser process, so a key of one renderer is
/// never valid for another.
static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default)]
struct PlayerResources {
    stream: Option<StreamId>,
    video: Option<VideoRingReader>,
    /// The current PCM ring (to hand to the renderer when captured).
    ring: Option<rustomium_ipc::os::SharedMemory>,
    /// The audio goes to the renderer's Web Audio graph.
    captured: bool,
}

struct Running {
    generation: u64,
    sender: rustomium_ipc::Sender<ToMedia>,
    transferer: Transferer,
    child: ChildProcess<ToMedia, FromMedia>,
    /// Its connection to the network service.
    net_connection: Option<rustomium_net::ConnectionId>,
    /// Registration with the browser's tracing (media processes).
    _trace: Option<rustomium_base::trace::RemoteControl>,
}

#[derive(Default)]
struct State {
    media: Option<Running>,
    generation: u64,
    players: HashMap<PlayerKey, PlayerResources>,
    /// Players that went with their media process: the renderer may still
    /// name them until it hears of it ([`MediaReply::ProcessGone`]).
    lost: HashSet<PlayerKey>,
    /// `AudioContext` outputs: request → stream.
    outputs: HashMap<u64, Option<StreamId>>,
    decoders: Option<Vec<DecoderSupport>>,
    launches: u32,
    closed: bool,
    /// Capture sources granted to the renderer (WebRTC v3): id → ring
    /// (sent again to a restarted media process).
    sources: HashMap<u64, (rustomium_ipc::os::SharedMemory, crate::capture::SourceRing)>,
}

struct Shared {
    config: HostConfig,
    launch: LaunchMedia,
    net: Option<NetClient>,
    port: RendererPort,
    audio: Option<AudioProvider>,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release(&self, res: PlayerResources) {
        if let (Some(id), Some(audio)) = (res.stream, &self.audio) {
            audio().remove_stream(id);
        }
    }
}

/// The media of one renderer (see the module documentation).
pub struct MediaHost {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for MediaHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaHost")
            .field("config", &self.shared.config)
            .field("players", &self.players())
            .finish_non_exhaustive()
    }
}

impl MediaHost {
    /// A host for one renderer. Nothing starts until the renderer asks
    /// for a player. `net` gives the media process its connection (bound
    /// to `config.lock`); `audio` the audio service for PCM rings.
    pub fn new(
        config: HostConfig,
        launch: LaunchMedia,
        net: Option<NetClient>,
        port: RendererPort,
        audio: Option<AudioProvider>,
    ) -> MediaHost {
        MediaHost {
            shared: Arc::new(Shared {
                config,
                launch,
                net,
                port,
                audio,
                state: Mutex::default(),
            }),
        }
    }

    /// Handles a renderer's request. An error is a protocol violation:
    /// the caller terminates the renderer.
    pub fn handle(&self, request: MediaRequest) -> Result<(), ValidationError> {
        request.validate()?;
        match request {
            MediaRequest::CreatePlayer { request } => {
                let reply = self.create_player(request);
                (self.shared.port.deliver)(reply);
                Ok(())
            }
            MediaRequest::DestroyPlayer { key } => {
                let mut state = self.shared.lock();
                let Some(res) = state.players.remove(&key) else {
                    if state.lost.remove(&key) {
                        return Ok(());
                    }
                    return Err(ValidationError::new(format!(
                        "unknown player key {}",
                        key.0
                    )));
                };
                if let Some(m) = &state.media {
                    let _ = m.sender.send(ToMedia::DestroyPlayer { key });
                }
                drop(state);
                self.shared.release(res);
                Ok(())
            }
            MediaRequest::CreateAudioOutput { request, format } => {
                let reply = self.create_output(request, format);
                (self.shared.port.deliver)(reply);
                Ok(())
            }
            MediaRequest::CaptureAudio { key } => {
                let mut state = self.shared.lock();
                if state.lost.contains(&key) {
                    return Ok(());
                }
                let Some(p) = state.players.get_mut(&key) else {
                    return Err(ValidationError::new(format!(
                        "unknown player key {}",
                        key.0
                    )));
                };
                if p.captured {
                    return Ok(());
                }
                p.captured = true;
                let stream = p.stream.take();
                let ring = p.ring.clone();
                drop(state);
                if let (Some(id), Some(audio)) = (stream, &self.shared.audio) {
                    audio().remove_stream(id);
                }
                if let Some(shm) = ring
                    && let Ok(ring) = self.shared.port.transferer.shared_memory(&shm)
                {
                    (self.shared.port.deliver)(MediaReply::CapturedAudio { key, ring });
                }
                Ok(())
            }
            MediaRequest::DestroyAudioOutput { request } => {
                let stream = self.shared.lock().outputs.remove(&request).flatten();
                if let (Some(id), Some(audio)) = (stream, &self.shared.audio) {
                    audio().remove_stream(id);
                }
                Ok(())
            }
        }
    }

    /// A PCM ring for an `AudioContext` of the renderer, mixed into its
    /// tab's audio (indicator and mute included).
    fn create_output(&self, request: u64, format: crate::ring::pcm::PcmFormat) -> MediaReply {
        let refused = MediaReply::AudioOutputRefused { request };
        let Some(audio) = &self.shared.audio else {
            return refused;
        };
        let mut state = self.shared.lock();
        if state.closed
            || state.outputs.len() >= MAX_AUDIO_OUTPUTS
            || state.outputs.contains_key(&request)
        {
            return refused;
        }
        let Ok(layout) = PcmLayout::new(format, WEBAUDIO_RING_FRAMES) else {
            return refused;
        };
        let Ok((shm, reader)) = pcm::create(layout) else {
            return refused;
        };
        let Ok(ring) = self.shared.port.transferer.shared_memory(&shm) else {
            return refused;
        };
        let service = audio();
        let stream = service.add_interactive_stream(self.shared.config.group, reader);
        let latency_us = service.latency().as_micros() as u64;
        state.outputs.insert(request, Some(stream));
        MediaReply::AudioOutput {
            request,
            ring,
            latency_us,
        }
    }

    fn create_player(&self, request: u64) -> MediaReply {
        let mut state = self.shared.lock();
        if state.closed || state.players.len() >= MAX_PLAYERS {
            return MediaReply::PlayerRefused { request };
        }
        if state.media.is_none()
            && let Err(e) = start(&self.shared, &mut state)
        {
            eprintln!("rustomium: cannot start the media process: {e}");
            return MediaReply::PlayerRefused { request };
        }
        let key = PlayerKey(NEXT_KEY.fetch_add(1, Ordering::Relaxed));
        let sent = state
            .media
            .as_ref()
            .is_some_and(|m| m.sender.send(ToMedia::CreatePlayer { key }).is_ok());
        if !sent {
            return MediaReply::PlayerRefused { request };
        }
        state.players.insert(key, PlayerResources::default());
        MediaReply::PlayerCreated { request, key }
    }

    /// Hands capture source `source` (a session the browser opened for
    /// this renderer) to the renderer's media process, starting the
    /// process if needed (WebRTC v3).
    pub fn add_capture_source(
        &self,
        source: u64,
        ring: rustomium_ipc::os::SharedMemory,
        layout: crate::capture::SourceRing,
    ) -> Result<(), String> {
        let mut state = self.shared.lock();
        if state.closed {
            return Err("the renderer is gone".into());
        }
        if state.media.is_none() {
            start(&self.shared, &mut state)?;
        }
        let m = state.media.as_ref().ok_or("no media process")?;
        let token = m
            .transferer
            .shared_memory(&ring)
            .map_err(|e| e.to_string())?;
        m.sender
            .send(ToMedia::CaptureSource {
                source,
                ring: token,
                layout,
            })
            .map_err(|_| "the media process exited".to_owned())?;
        state.sources.insert(source, (ring, layout));
        Ok(())
    }

    /// Capture source `source` ended (the media process's readers stop).
    pub fn remove_capture_source(&self, source: u64) {
        let mut state = self.shared.lock();
        if state.sources.remove(&source).is_some()
            && let Some(m) = &state.media
        {
            let _ = m.sender.send(ToMedia::CaptureEnded { source });
        }
    }

    /// Players of the renderer.
    pub fn players(&self) -> usize {
        self.shared.lock().players.len()
    }

    /// Whether `key` belongs to this renderer.
    pub fn owns(&self, key: PlayerKey) -> bool {
        self.shared.lock().players.contains_key(&key)
    }

    /// Whether the media process is running.
    pub fn is_running(&self) -> bool {
        self.shared.lock().media.is_some()
    }

    /// How many times the media process was started.
    pub fn launches(&self) -> u32 {
        self.shared.lock().launches
    }

    /// The media process's OS process id (`None`: not running, or a thread).
    pub fn media_pid(&self) -> Option<u32> {
        self.shared
            .lock()
            .media
            .as_ref()
            .and_then(|m| m.child.pid())
    }

    /// The media process's connection to the network service, if it runs
    /// (to find its bytes in a [`rustomium_net::TrafficReport`]).
    pub fn media_net_connection(&self) -> Option<rustomium_net::ConnectionId> {
        self.shared.lock().media.as_ref()?.net_connection
    }

    /// Kills the media process at once (the task manager's "End
    /// process"). Its players fail and the renderer is told the process
    /// crashed, as for any crash; a new one starts on the next player
    /// request. Returns whether a process was running.
    pub fn terminate_media(&self) -> bool {
        match self.shared.lock().media.as_ref() {
            Some(m) => {
                m.child.killer().kill();
                true
            }
            None => false,
        }
    }

    /// The newest frame of a player's video ring (the compositor's
    /// source, M2), if it has one.
    pub fn newest_frame(&self, key: PlayerKey) -> Option<video::VideoFrame> {
        self.shared
            .lock()
            .players
            .get_mut(&key)
            .and_then(|p| p.video.as_mut())
            .and_then(VideoRingReader::newest)
    }

    /// Asks the running media process which OS decoders work in it and
    /// waits up to `timeout` for the answer (`None`: not running or no
    /// answer).
    pub fn probe_decoders(&self, timeout: Duration) -> Option<Vec<DecoderSupport>> {
        {
            let mut state = self.shared.lock();
            state.decoders = None;
            state
                .media
                .as_ref()?
                .sender
                .send(ToMedia::ProbeDecoders)
                .ok()?;
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(d) = self.shared.lock().decoders.take() {
                return Some(d);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// Stops the media process (the renderer is gone). Also done on drop.
    pub fn shutdown(&self) {
        let (media, players, outputs) = {
            let mut state = self.shared.lock();
            state.closed = true;
            (
                state.media.take(),
                std::mem::take(&mut state.players),
                std::mem::take(&mut state.outputs),
            )
        };
        for (_, res) in players {
            self.shared.release(res);
        }
        if let Some(audio) = &self.shared.audio {
            for id in outputs.into_values().flatten() {
                audio().remove_stream(id);
            }
        }
        if let Some(m) = media {
            let _ = m.sender.send(ToMedia::Shutdown);
            retire(m);
        }
    }
}

impl Drop for MediaHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Lets a media process exit (or kills it) without blocking the caller.
fn retire(m: Running) {
    let _ = std::thread::Builder::new()
        .name("rustomium-media-shutdown".into())
        .spawn(move || {
            drop(m.sender);
            m.child.join();
        });
}

/// Starts the media process and links it to the renderer.
fn start(shared: &Arc<Shared>, state: &mut State) -> Result<(), String> {
    let mut child = (shared.launch)().map_err(|e| e.to_string())?;
    state.launches += 1;
    let transferer = child.transferer().clone();
    let killer = child.killer();
    let err = |e: std::io::Error| e.to_string();
    let mut net_connection = None;
    let net = match &shared.net {
        Some(net) => {
            let (connection, link) = net.connect_link(shared.config.lock.clone()).map_err(err)?;
            net_connection = Some(connection);
            let killer = killer.clone();
            net.watch_connection(
                connection,
                Box::new(move |violation| {
                    if let Some(v) = violation {
                        eprintln!("rustomium: media process terminated: network violation: {v}");
                        killer.kill();
                    }
                }),
            );
            Some(transferer.link(link).map_err(err)?)
        }
        None => None,
    };
    let sender = child.endpoint.sender.clone();
    let send = |msg: ToMedia| {
        sender
            .send(msg)
            .map_err(|_| "media process exited during startup".to_owned())
    };
    send(ToMedia::Init {
        lock: shared.config.lock.clone(),
        net,
        idle_exit_ms: shared.config.idle_exit.as_millis() as u64,
    })?;
    // The renderer's direct link: OS pipes unless both ends are threads.
    let (media_end, renderer_end) = if transferer.is_os() || shared.port.transferer.is_os() {
        rustomium_ipc::os::os_link().map_err(err)?
    } else {
        rustomium_ipc::os::local_link()
    };
    send(ToMedia::Renderer {
        link: transferer.link(media_end).map_err(err)?,
    })?;
    let link = shared.port.transferer.link(renderer_end).map_err(err)?;
    (shared.port.deliver)(MediaReply::Connected { link });
    state.generation += 1;
    let generation = state.generation;
    let (_, dummy) = rustomium_ipc::channel(rustomium_ipc::Transport::InProcess);
    let receiver = std::mem::replace(&mut child.endpoint.receiver, dummy);
    let weak = Arc::downgrade(shared);
    let pid = child.pid();
    std::thread::Builder::new()
        .name("rustomium-media-pump".into())
        .spawn(move || pump(&receiver, &weak, generation, pid))
        .map_err(err)?;
    let trace = child.is_out_of_process().then(|| {
        let sender = sender.clone();
        rustomium_base::trace::register_remote(move |c| sender.send(ToMedia::Trace(c)).is_ok())
    });
    for (&source, (ring, layout)) in &state.sources {
        if let Ok(token) = transferer.shared_memory(ring) {
            let _ = sender.send(ToMedia::CaptureSource {
                source,
                ring: token,
                layout: *layout,
            });
        }
    }
    state.media = Some(Running {
        generation,
        sender,
        transferer,
        child,
        net_connection,
        _trace: trace,
    });
    Ok(())
}

/// Reads one media process's messages until it exits.
fn pump(receiver: &Receiver<FromMedia>, weak: &Weak<Shared>, generation: u64, pid: Option<u32>) {
    // A normal exit announces itself (idle, or the renderer is gone).
    let mut idle = false;
    let crashed = loop {
        let msg = receiver.recv();
        let Some(shared) = weak.upgrade() else {
            return;
        };
        match msg {
            Ok(FromMedia::Idle | FromMedia::RendererGone) => idle = true,
            // What the process recorded, for the browser's tracing session.
            Ok(FromMedia::Trace(chunk)) => rustomium_base::trace::deliver_from(*chunk, pid),
            Ok(msg) => {
                if let Err(reason) = media_message(&shared, generation, msg) {
                    eprintln!("rustomium: media process terminated: {reason}");
                    break true;
                }
            }
            Err(RecvError::Disconnected) => break !idle,
            Err(e) => {
                eprintln!("rustomium: media process terminated: undecodable message: {e}");
                break true;
            }
        }
    };
    let Some(shared) = weak.upgrade() else {
        return;
    };
    let (media, players) = {
        let mut state = shared.lock();
        if state
            .media
            .as_ref()
            .is_none_or(|m| m.generation != generation)
        {
            return;
        }
        let players = std::mem::take(&mut state.players);
        state.lost.extend(players.keys());
        (state.media.take(), players)
    };
    for (_, res) in players {
        shared.release(res);
    }
    if let Some(m) = media {
        m.child.killer().kill();
        retire(m);
    }
    (shared.port.deliver)(MediaReply::ProcessGone { crashed });
}

/// Handles one message of the current media process; an error terminates
/// it.
fn media_message(shared: &Shared, generation: u64, msg: FromMedia) -> Result<(), String> {
    msg.validate().map_err(|e| e.reason().to_owned())?;
    let mut state = shared.lock();
    let Some(media) = state.media.as_ref().filter(|m| m.generation == generation) else {
        return Ok(());
    };
    let (sender, transferer) = (media.sender.clone(), media.transferer.clone());
    let owned = |state: &State, key: PlayerKey| {
        if state.players.contains_key(&key) {
            Ok(())
        } else {
            Err(format!("unknown player key {}", key.0))
        }
    };
    match msg {
        FromMedia::Ready | FromMedia::Idle | FromMedia::RendererGone | FromMedia::Trace(_) => {}
        FromMedia::NeedAudioRing { key, format } => {
            owned(&state, key)?;
            let layout =
                PcmLayout::for_duration(format, PCM_RING_SECONDS).map_err(|e| e.to_string())?;
            let (shm, reader) = pcm::create(layout).map_err(|e| e.to_string())?;
            let ring = transferer.shared_memory(&shm).map_err(|e| e.to_string())?;
            let captured = state.players.get(&key).is_some_and(|p| p.captured);
            // A captured player's audio goes to the renderer's graph.
            let stream = if captured {
                None
            } else {
                shared
                    .audio
                    .as_ref()
                    .map(|audio| audio().add_stream(shared.config.group, reader))
            };
            if captured && let Ok(token) = shared.port.transferer.shared_memory(&shm) {
                (shared.port.deliver)(MediaReply::CapturedAudio { key, ring: token });
            }
            if let Some(p) = state.players.get_mut(&key) {
                p.ring = Some(shm);
                let old = std::mem::replace(&mut p.stream, stream);
                if let (Some(old), Some(audio)) = (old, &shared.audio) {
                    audio().remove_stream(old);
                }
            }
            let _ = sender.send(ToMedia::AudioRing { key, ring });
        }
        FromMedia::NeedVideoRing {
            key,
            width,
            height,
            format,
        } => {
            owned(&state, key)?;
            let layout = VideoLayout::for_frames(VIDEO_SLOTS, width, height, format)
                .map_err(|e| e.to_string())?;
            let (shm, reader) = video::create(layout).map_err(|e| e.to_string())?;
            let ring = transferer.shared_memory(&shm).map_err(|e| e.to_string())?;
            if let Some(p) = state.players.get_mut(&key) {
                p.video = Some(reader);
            }
            let _ = sender.send(ToMedia::VideoRing { key, ring });
        }
        FromMedia::Decoders(list) => state.decoders = Some(list),
        FromMedia::Fence => {
            let _ = sender.send(ToMedia::Fence);
        }
        FromMedia::RendererViolation(reason) => {
            drop(state);
            (shared.port.terminate)(reason);
        }
    }
    Ok(())
}

/// Claims a [`MediaReply::Connected`] link in the renderer.
pub(crate) fn claim_link(
    link: rustomium_ipc::os::TransferToken,
) -> std::io::Result<
    rustomium_ipc::Endpoint<crate::protocol::RendererToMedia, crate::protocol::MediaToRenderer>,
> {
    LinkEnd::claim(link)?.into_endpoint()
}
