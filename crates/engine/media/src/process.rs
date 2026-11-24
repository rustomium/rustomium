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
//! Milestone M0 has no demuxers or decoders yet: players exist (their keys
//! are checked like capabilities) and every load fails with
//! `MEDIA_ERR_SRC_NOT_SUPPORTED`. The PCM and frame rings the browser
//! hands over are opened and validated.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_ipc::os::{LinkEnd, SharedMemory};
use rustomium_ipc::{Endpoint, RecvError, Sender, Validate};
use rustomium_net::NetClient;

use crate::protocol::{
    DecoderSupport, FromMedia, MediaErrorCode, MediaToRenderer, PlayerKey, RendererToMedia, ToMedia,
};
use crate::ring::pcm::PcmRingWriter;
use crate::ring::video::VideoRingWriter;

/// One media element's pipeline.
#[derive(Debug, Default)]
struct Player {
    audio: Option<PcmRingWriter>,
    video: Option<VideoRingWriter>,
}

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
    renderer: Option<(u64, Sender<MediaToRenderer>)>,
    players: HashMap<PlayerKey, Player>,
    /// The site-locked network connection (fetches start in M1).
    net: Option<NetClient>,
    idle_exit: Option<Duration>,
    idle_since: Instant,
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
                self.renderer = Some((g, endpoint.sender));
            }
            ToMedia::CreatePlayer { key } => {
                self.players.entry(key).or_default();
            }
            ToMedia::DestroyPlayer { key } => {
                self.players.remove(&key);
                self.idle_since = Instant::now();
            }
            ToMedia::AudioRing { key, ring } => {
                // Rings for unknown players are ignored (the player was
                // destroyed meanwhile); broken rings are not used.
                if let Some(player) = self.players.get_mut(&key) {
                    player.audio = SharedMemory::claim(ring)
                        .ok()
                        .and_then(|shm| PcmRingWriter::open(shm).ok());
                }
            }
            ToMedia::VideoRing { key, ring } => {
                if let Some(player) = self.players.get_mut(&key) {
                    player.video = SharedMemory::claim(ring)
                        .ok()
                        .and_then(|shm| VideoRingWriter::open(shm).ok());
                }
            }
            ToMedia::ProbeDecoders => {
                let _ = self.control.send(FromMedia::Decoders(probe_decoders()));
            }
            ToMedia::Shutdown => return Next::Exit,
        }
        Next::Continue
    }

    fn renderer(&mut self, msg: RendererToMedia) {
        let key = msg.key();
        if let Err(e) = msg.validate() {
            self.violation(format!("invalid media command: {}", e.reason()));
            return;
        }
        if !self.players.contains_key(&key) {
            // Keys are capabilities: the browser never created this one for
            // the renderer.
            self.violation(format!("unknown player key {}", key.0));
            return;
        }
        if let RendererToMedia::Load { .. } = msg {
            // No demuxers or decoders yet (M1).
            self.to_renderer(MediaToRenderer::Error {
                key,
                code: MediaErrorCode::SrcNotSupported,
                message: "no supported media".into(),
            });
        }
    }

    fn violation(&mut self, reason: String) {
        let _ = self.control.send(FromMedia::RendererViolation(reason));
        // Stop listening to the renderer; the browser terminates it.
        self.renderer = None;
    }

    fn to_renderer(&self, msg: MediaToRenderer) {
        if let Some((_, sender)) = &self.renderer {
            let _ = sender.send(msg);
        }
    }

    fn idle_expired(&self) -> bool {
        self.players.is_empty()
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
        players: HashMap::new(),
        net: None,
        idle_exit: None,
        idle_since: Instant::now(),
    };
    let mut generation = 0;
    loop {
        let input = match rx.recv_timeout(TICK) {
            Ok(input) => input,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if process.idle_expired() {
                    let _ = process.control.send(FromMedia::Idle);
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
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
                if process.renderer.as_ref().is_none_or(|(cur, _)| *cur != g) {
                    // A replaced link (or one dropped after a violation).
                    continue;
                }
                match msg {
                    Ok(msg) => process.renderer(msg),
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
    drop(process.net.take());
}
