//! The media process (docs/design-media.md §5.2, decision D1): one per
//! renderer, with the renderer's site lock, sandboxed like a renderer
//! (`ProcessKind::Utility`, `Level::Strict`; `--process-type=media`).
//!
//! It serves two links: the browser's control link ([`ToMedia`] /
//! [`FromMedia`]) and the renderer's link ([`RendererToMedia`] /
//! [`MediaToRenderer`]), which the browser brokers. It exits when either
//! closes, on [`ToMedia::Shutdown`], or after the idle time without
//! players.
//!
//! Each player ([`crate::player`]) downloads through this process's
//! site-locked network connection, decodes, and writes PCM and video
//! frames into the rings the browser created for it; its events go
//! straight to the renderer.
//! Player keys are checked like capabilities. The process exits after the
//! idle time without players, and blocks (no timer) while it has some.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{LinkEnd, SharedMemory};
use rustomium_ipc::{Endpoint, RecvError, Sender, Validate};
use rustomium_net::NetClient;

use crate::player::PlayerHandle;
use crate::protocol::PlayerEvent;
use crate::protocol::{
    DecoderSupport, FromMedia, MediaToRenderer, PlayerKey, RendererToMedia, ToMedia,
};
use crate::ring::pcm::PcmRingWriter;
use crate::ring::video::VideoRingWriter;

/// One media element's pipeline.
#[derive(Debug)]
struct Player {
    handle: PlayerHandle,
}

/// The renderer link's sender, shared with the players' threads.
type RendererOut = Arc<Mutex<Option<Sender<MediaToRenderer>>>>;

enum Input {
    Control(Result<ToMedia, RecvError>),
    /// From the renderer link with this generation.
    Renderer(u64, Result<RendererToMedia, RecvError>),
}

/// Forwards a receiver's messages to the process's input queue until it
/// disconnects.
fn forward<T: rustomium_ipc::Message>(
    receiver: rustomium_ipc::Receiver<T>,
    tx: mpsc::Sender<Input>,
    wrap: impl Fn(Result<T, RecvError>) -> Input + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("rustomium-media-link".into())
        .spawn(move || {
            loop {
                let msg = receiver.recv();
                let end = matches!(msg, Err(RecvError::Disconnected));
                if tx.send(wrap(msg)).is_err() || end {
                    return;
                }
            }
        });
}

struct MediaProcess {
    control: Sender<FromMedia>,
    renderer: Option<u64>,
    out: RendererOut,
    players: HashMap<PlayerKey, Player>,
    /// Players that were destroyed: the renderer's last commands for them
    /// may still come in, as they take another way than the browser's
    /// [`ToMedia::DestroyPlayer`].
    destroyed: HashSet<PlayerKey>,
    /// The renderer's commands from the first one on that names a player
    /// not known yet, until the browser's answer to [`FromMedia::Fence`].
    held: Vec<RendererToMedia>,
    /// The site-locked network connection the players fetch through.
    net: Option<NetClient>,
    idle_exit: Option<Duration>,
    idle_since: Instant,
    /// `decodeAudioData` files being received: (player, request) → bytes.
    decodes: HashMap<(PlayerKey, u64), Vec<u8>>,
    /// The capture sources granted to the renderer (WebRTC v3).
    hub: Arc<crate::capture::hub::Hub>,
    /// The renderer's senders (encoders, WebRTC v3).
    senders: crate::live::send::Senders,
    /// The renderer's media jobs (recorders).
    jobs: crate::jobs::Jobs,
}

/// What handling a message decided.
enum Next {
    Continue,
    Exit,
}

impl MediaProcess {
    fn control(&mut self, msg: ToMedia, tx: &mpsc::Sender<Input>, generation: &mut u64) -> Next {
        match msg {
            ToMedia::Init {
                lock,
                net,
                idle_exit_ms,
            } => {
                self.idle_exit = (idle_exit_ms > 0).then(|| Duration::from_millis(idle_exit_ms));
                if let Some(token) = net
                    && let Ok(client) = LinkEnd::claim(token)
                        .and_then(LinkEnd::into_endpoint)
                        .and_then(NetClient::from_endpoint)
                {
                    client.set_site_lock(lock);
                    self.net = Some(client);
                }
                let _ = self.control.send(FromMedia::Ready);
            }
            ToMedia::Renderer { link } => {
                let Ok(endpoint) = LinkEnd::claim(link)
                    .and_then(LinkEnd::into_endpoint::<MediaToRenderer, RendererToMedia>)
                else {
                    return Next::Exit;
                };
                *generation += 1;
                let g = *generation;
                forward(endpoint.receiver, tx.clone(), move |m| {
                    Input::Renderer(g, m)
                });
                self.renderer = Some(g);
                *self.out.lock().unwrap_or_else(PoisonError::into_inner) = Some(endpoint.sender);
            }
            ToMedia::CreatePlayer { key } => {
                if !self.players.contains_key(&key) {
                    let out = self.out.clone();
                    let control = self.control.clone();
                    let video_control = self.control.clone();
                    let handle = PlayerHandle::start(
                        self.net.clone(),
                        Some(self.hub.clone()),
                        Arc::new(move |load, event| {
                            if let Some(s) =
                                out.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
                            {
                                let _ = s.send(MediaToRenderer { key, load, event });
                            }
                        }),
                        Arc::new(move |format| {
                            let _ = control.send(FromMedia::NeedAudioRing { key, format });
                        }),
                        Arc::new(move |width, height, format| {
                            let _ = video_control.send(FromMedia::NeedVideoRing {
                                key,
                                width,
                                height,
                                format,
                            });
                        }),
                    );
                    self.players.insert(key, Player { handle });
                }
            }
            ToMedia::DestroyPlayer { key } => {
                if self.players.remove(&key).is_some() {
                    self.destroyed.insert(key);
                }
                self.idle_since = Instant::now();
            }
            ToMedia::AudioRing { key, ring } => {
                // Rings for unknown players are ignored (the player was
                // destroyed meanwhile); broken rings are not used.
                if let Some(player) = self.players.get_mut(&key)
                    && let Some(writer) = SharedMemory::claim(ring)
                        .ok()
                        .and_then(|shm| PcmRingWriter::open(shm).ok())
                {
                    player.handle.ring(writer);
                }
            }
            ToMedia::VideoRing { key, ring } => {
                if let Some(player) = self.players.get_mut(&key)
                    && let Some(writer) = SharedMemory::claim(ring)
                        .ok()
                        .and_then(|shm| VideoRingWriter::open(shm).ok())
                {
                    player.handle.video_ring(writer);
                }
            }
            ToMedia::CaptureSource {
                source,
                ring,
                layout,
            } => {
                if let Ok(shm) = SharedMemory::claim(ring) {
                    self.hub.add(source, shm, layout);
                }
            }
            ToMedia::CaptureEnded { source } => {
                self.hub.remove(source);
                self.idle_since = Instant::now();
            }
            ToMedia::ProbeDecoders => {
                let _ = self.control.send(FromMedia::Decoders(probe_decoders()));
            }
            ToMedia::Trace(control) => {
                for chunk in rustomium_base::trace::handle_control(control) {
                    let _ = self.control.send(FromMedia::Trace(Box::new(chunk)));
                }
            }
            ToMedia::Fence => {
                // The browser's messages from before the question are in:
                // the first command's player is known now, or made up. (The
                // others came later, maybe with players of their own.)
                for (i, msg) in std::mem::take(&mut self.held).into_iter().enumerate() {
                    if self.renderer.is_none() {
                        break;
                    }
                    self.renderer(msg, i == 0);
                }
            }
            ToMedia::Shutdown => return Next::Exit,
        }
        Next::Continue
    }

    /// Handles a command of the renderer. `settled`: a player it names that
    /// is not known now was never created for it.
    fn renderer(&mut self, msg: RendererToMedia, settled: bool) {
        if !self.held.is_empty() {
            self.held.push(msg);
            return;
        }
        if let Err(e) = msg.validate() {
            self.violation(format!("invalid media command: {}", e.reason()));
            return;
        }
        // Senders are named by the renderer, not by player keys.
        let msg = match self.senders.command(msg, self.net.as_ref(), &self.hub) {
            Some(m) => m,
            None => return,
        };
        let key = msg.key();
        if !self.players.contains_key(&key) {
            if self.destroyed.contains(&key) {
                return;
            }
            if !settled {
                // Its creation may still be on the way.
                self.held.push(msg);
                let _ = self.control.send(FromMedia::Fence);
                return;
            }
            // Keys are capabilities: the browser never created this one for
            // the renderer.
            self.violation(format!("unknown player key {}", key.0));
            return;
        }
        if let RendererToMedia::DecodeAudio {
            request,
            bytes,
            last,
            ..
        } = msg
        {
            self.decode_audio(key, request, bytes, last);
            return;
        }
        if let RendererToMedia::Job { job, cmd, .. } = msg {
            let out = self.out.clone();
            let events: crate::jobs::JobEvents = Arc::new(move |job, event| {
                if let Some(s) = out.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                    let _ = s.send(MediaToRenderer {
                        key,
                        load: 0,
                        event: PlayerEvent::Job { job, event },
                    });
                }
            });
            self.jobs.command(job, cmd, &self.hub, &events);
            return;
        }
        if let Some(p) = self.players.get(&key) {
            p.handle.command(msg);
        }
    }

    /// Collects a `decodeAudioData` file and decodes it on a thread of
    /// its own, answering in chunks.
    fn decode_audio(&mut self, key: PlayerKey, request: u64, bytes: Vec<u8>, last: bool) {
        let file = self.decodes.entry((key, request)).or_default();
        if file.len() + bytes.len() > crate::protocol::MAX_DECODE_FILE {
            self.decodes.remove(&(key, request));
            self.violation("decodeAudioData file too large".into());
            return;
        }
        file.extend_from_slice(&bytes);
        if !last {
            return;
        }
        let file = self.decodes.remove(&(key, request)).unwrap_or_default();
        let out = self.out.clone();
        let _ = std::thread::Builder::new()
            .name("rustomium-media-decode-audio".into())
            .spawn(move || {
                let send = |event: PlayerEvent| {
                    if let Some(s) = out.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                        let _ = s.send(MediaToRenderer {
                            key,
                            load: 0,
                            event,
                        });
                    }
                };
                let empty = crate::ring::pcm::PcmFormat {
                    sample_rate: 48_000,
                    channels: 1,
                };
                match crate::decode::decode_all(file) {
                    Ok((format, samples)) => {
                        let step = crate::protocol::MAX_DECODED_CHUNK
                            / format.channels.max(1) as usize
                            * format.channels.max(1) as usize;
                        let mut chunks = samples.chunks(step.max(1)).peekable();
                        if chunks.peek().is_none() {
                            send(PlayerEvent::AudioDecoded {
                                request,
                                format,
                                samples: Vec::new(),
                                last: true,
                                error: Some("no audio".into()),
                            });
                        }
                        while let Some(c) = chunks.next() {
                            send(PlayerEvent::AudioDecoded {
                                request,
                                format,
                                samples: c.to_vec(),
                                last: chunks.peek().is_none(),
                                error: None,
                            });
                        }
                    }
                    Err(e) => send(PlayerEvent::AudioDecoded {
                        request,
                        format: empty,
                        samples: Vec::new(),
                        last: true,
                        error: Some(e.to_string().chars().take(256).collect()),
                    }),
                }
            });
    }

    fn violation(&mut self, reason: String) {
        let _ = self.control.send(FromMedia::RendererViolation(reason));
        // Stop listening to the renderer; the browser terminates it.
        self.renderer = None;
        *self.out.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn idle_expired(&self) -> bool {
        self.players.is_empty()
            && self.hub.is_empty()
            && self.senders.is_empty()
            && self.jobs.is_empty()
            && self
                .idle_exit
                .is_some_and(|d| self.idle_since.elapsed() >= d)
    }
}

/// The OS decoders that work in this process.
fn probe_decoders() -> Vec<DecoderSupport> {
    #[cfg(feature = "native")]
    {
        use rustomium_media_native::{OsCodec, probe_os_decoder};
        // COM state stays off the process's main loop thread.
        std::thread::spawn(|| {
            OsCodec::ALL
                .iter()
                .filter_map(|&c| probe_os_decoder(c).ok())
                .map(|d| DecoderSupport {
                    codec: format!("{:?}", d.codec),
                    name: d.name,
                    hardware: d.hardware,
                })
                .collect()
        })
        .join()
        .unwrap_or_default()
    }
    #[cfg(not(feature = "native"))]
    {
        Vec::new()
    }
}

/// How often the idle timer is checked.
const TICK: Duration = Duration::from_millis(250);

/// Entry point of the media process (a [`ChildMain`](rustomium_ipc::ChildMain)
/// for `ProcessKind::Utility` started as `--process-type=media`).
pub fn media_process_main(endpoint: Endpoint<FromMedia, ToMedia>) {
    let Endpoint { sender, receiver } = endpoint;
    let (tx, rx) = mpsc::channel();
    forward(receiver, tx.clone(), Input::Control);
    let mut process = MediaProcess {
        control: sender,
        renderer: None,
        out: Arc::default(),
        players: HashMap::new(),
        destroyed: HashSet::new(),
        held: Vec::new(),
        net: None,
        idle_exit: None,
        idle_since: Instant::now(),
        decodes: HashMap::new(),
        hub: Arc::default(),
        senders: crate::live::send::Senders::default(),
        jobs: crate::jobs::Jobs::default(),
    };
    let mut generation = 0;
    loop {
        // With players there is nothing to time: block until a message.
        let input = if process.players.is_empty() && process.hub.is_empty() {
            match rx.recv_timeout(TICK) {
                Ok(input) => input,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if process.idle_expired() {
                        let _ = process.control.send(FromMedia::Idle);
                        break;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(input) => input,
                Err(_) => break,
            }
        };
        match input {
            Input::Control(Ok(msg)) => {
                if let Next::Exit = process.control(msg, &tx, &mut generation) {
                    break;
                }
            }
            // The browser is gone.
            Input::Control(Err(RecvError::Disconnected)) => break,
            // Undecodable bytes from the browser: ignore them.
            Input::Control(Err(_)) => {}
            Input::Renderer(g, msg) => {
                if process.renderer.is_none_or(|cur| cur != g) {
                    // A replaced link (or one dropped after a violation).
                    continue;
                }
                match msg {
                    Ok(msg) => process.renderer(msg, false),
                    // The renderer is gone: so is this process.
                    Err(RecvError::Disconnected) => {
                        let _ = process.control.send(FromMedia::RendererGone);
                        break;
                    }
                    Err(e) => process.violation(format!("undecodable message: {e}")),
                }
            }
        }
    }
    process.players.clear();
    process.senders.clear();
    process.jobs.clear();
    process.hub.clear();
    *process.out.lock().unwrap_or_else(PoisonError::into_inner) = None;
    drop(process.net.take());
}
