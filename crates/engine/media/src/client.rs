//! The renderer's side (docs/design-media.md §5.1): keeps the link to the
//! renderer's media process that the browser brokered and the player keys
//! the browser created for this renderer, and routes media elements'
//! commands to their players.
//!
//! Elements are named by renderer-wide ids (the bindings allocate them);
//! the first command of an element asks the browser for a player
//! ([`MediaRequest::CreatePlayer`]) and commands wait until its key
//! arrives. Events from the media process are validated and mapped back
//! to elements; a forwarder thread ([`MediaClient::set_forwarder`]) hands
//! them to the renderer's event loop.

use std::collections::{HashMap, HashSet};

use rustomium_ipc::{Endpoint, Validate};

use crate::element::Command;
use crate::protocol::{
    CorsMode, MediaReply, MediaRequest, MediaToRenderer, PlayerKey, RendererToMedia,
};

/// The element id of the renderer's decoder "player": `decodeAudioData`
/// files go to the media process through it.
pub const DECODER: u64 = u64::MAX;

/// Per-load parameters the element state machine does not track.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadParams {
    /// The `crossorigin` state.
    pub cors: CorsMode,
    /// The document's origin.
    pub origin: String,
    /// The `Referer` to send.
    pub referrer: Option<String>,
    /// The element is a `<video>`.
    pub video: bool,
    /// The URL is a `MediaSource` object URL (nothing is fetched).
    pub mse: bool,
    /// The URL stands for a `MediaStream` (`srcObject`) with these tracks:
    /// the load is a [`RendererToMedia::LoadStream`].
    pub stream: Option<Vec<crate::protocol::StreamTrack>>,
    /// What redirects are checked against (Content Security Policy).
    pub csp: Option<Box<rustomium_csp::Guard>>,
}

#[derive(Debug)]
enum Slot {
    /// Waiting for the browser's answer; commands queue meanwhile.
    Requested {
        request: u64,
        queue: Vec<(Command, LoadParams)>,
    },
    Ready(PlayerKey),
    /// The browser refused (too many players): commands are dropped.
    Refused,
}

/// What a browser reply means for elements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientNotice {
    /// The element got no player: it fails like an unsupported resource.
    Refused(u64),
    /// The media process ended: these elements lost their players
    /// (`crashed`: it did not exit normally).
    Lost(Vec<u64>, bool),
    /// A player arrived for an element that is gone: send this request to
    /// the browser to end it.
    Destroy(MediaRequest),
}

/// Receives the media process's events (on the forwarder thread).
pub type Forwarder = std::sync::Arc<dyn Fn(MediaToRenderer) + Send + Sync>;

/// A renderer's media state.
#[derive(Default)]
pub struct MediaClient {
    link: Option<Endpoint<RendererToMedia, MediaToRenderer>>,
    sender: Option<rustomium_ipc::Sender<RendererToMedia>>,
    keys: HashSet<PlayerKey>,
    next_request: u64,
    slots: HashMap<u64, Slot>,
    by_key: HashMap<PlayerKey, u64>,
    /// Player requests made for elements (others are the caller's own).
    element_requests: HashSet<u64>,
    forwarder: Option<Forwarder>,
}

impl std::fmt::Debug for MediaClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaClient")
            .field("connected", &self.is_connected())
            .field("players", &self.keys.len())
            .finish_non_exhaustive()
    }
}

impl MediaClient {
    /// A client without a media process.
    pub fn new() -> MediaClient {
        MediaClient::default()
    }

    /// Hands every later event of the media process to `forwarder`, from
    /// a thread of its own (instead of [`MediaClient::try_recv`]).
    pub fn set_forwarder(&mut self, forwarder: Forwarder) {
        self.forwarder = Some(forwarder);
    }

    /// The request for a new player (send it to the browser as
    /// `FromRenderer::Media`); returns the request id the answer will carry.
    pub fn create_player(&mut self) -> (u64, MediaRequest) {
        self.next_request += 1;
        let request = self.next_request;
        (request, MediaRequest::CreatePlayer { request })
    }

    /// The request that ends a player (send it to the browser).
    pub fn destroy_player(&mut self, key: PlayerKey) -> MediaRequest {
        self.keys.remove(&key);
        self.by_key.remove(&key);
        MediaRequest::DestroyPlayer { key }
    }

    /// Follows a browser reply (`ToRenderer::Media`).
    pub fn reply(&mut self, reply: &MediaReply) -> Option<ClientNotice> {
        match reply {
            MediaReply::Connected { link } => {
                self.link = None;
                self.sender = None;
                let Ok(endpoint) = crate::host::claim_link(*link) else {
                    return None;
                };
                match &self.forwarder {
                    Some(forward) => {
                        let Endpoint { sender, receiver } = endpoint;
                        self.sender = Some(sender);
                        let forward = forward.clone();
                        let _ = std::thread::Builder::new()
                            .name("rustomium-media-events".into())
                            .spawn(move || {
                                loop {
                                    match receiver.recv() {
                                        Ok(m) => forward(m),
                                        Err(rustomium_ipc::RecvError::Disconnected) => return,
                                        // Undecodable: ignored (the media
                                        // process is less trusted).
                                        Err(_) => {}
                                    }
                                }
                            });
                    }
                    None => {
                        self.sender = Some(endpoint.sender.clone());
                        self.link = Some(endpoint);
                    }
                }
                None
            }
            MediaReply::PlayerCreated { request, key } => {
                self.keys.insert(*key);
                let element = self.slots.iter().find_map(|(e, s)| match s {
                    Slot::Requested { request: r, .. } if r == request => Some(*e),
                    _ => None,
                });
                let ours = self.element_requests.remove(request);
                let Some(element) = element else {
                    return ours.then(|| ClientNotice::Destroy(self.destroy_player(*key)));
                };
                let Some(Slot::Requested { queue, .. }) =
                    self.slots.insert(element, Slot::Ready(*key))
                else {
                    return None;
                };
                self.by_key.insert(*key, element);
                for (cmd, params) in queue {
                    self.send_cmd(*key, cmd, &params);
                }
                None
            }
            MediaReply::PlayerRefused { request } => {
                self.element_requests.remove(request);
                let element = self.slots.iter().find_map(|(e, s)| match s {
                    Slot::Requested { request: r, .. } if r == request => Some(*e),
                    _ => None,
                })?;
                self.slots.insert(element, Slot::Refused);
                Some(ClientNotice::Refused(element))
            }
            // Audio outputs are the Web Audio bindings' (the renderer
            // routes them).
            MediaReply::AudioOutput { .. }
            | MediaReply::AudioOutputRefused { .. }
            | MediaReply::CapturedAudio { .. } => None,
            MediaReply::ProcessGone { crashed } => {
                self.link = None;
                self.sender = None;
                self.keys.clear();
                self.by_key.clear();
                let lost: Vec<u64> = self
                    .slots
                    .iter()
                    .filter(|(_, s)| matches!(s, Slot::Ready(_)))
                    .map(|(e, _)| *e)
                    .collect();
                for e in &lost {
                    self.slots.remove(e);
                }
                Some(ClientNotice::Lost(lost, *crashed))
            }
        }
    }

    /// The element whose player is `key`.
    pub fn element_of_key(&self, key: PlayerKey) -> Option<u64> {
        self.by_key.get(&key).copied()
    }

    /// Whether the browser created `key` for this renderer.
    pub fn has_player(&self, key: PlayerKey) -> bool {
        self.keys.contains(&key)
    }

    /// The player of element `element`, once the browser created it.
    pub fn player_of(&self, element: u64) -> Option<PlayerKey> {
        match self.slots.get(&element)? {
            Slot::Ready(key) => Some(*key),
            Slot::Requested { .. } | Slot::Refused => None,
        }
    }

    /// Whether the renderer has a link to its media process.
    pub fn is_connected(&self) -> bool {
        self.sender.is_some()
    }

    /// Sends a command to the media process; `false` without a link.
    pub fn send_raw(&self, msg: RendererToMedia) -> bool {
        self.sender.as_ref().is_some_and(|s| s.send(msg).is_ok())
    }

    /// A sender to the media process (`None` without a link), for
    /// commands sent from elsewhere on the renderer's thread (a blocking
    /// frame grab for `drawImage(video)`).
    pub fn sender(&self) -> Option<rustomium_ipc::Sender<RendererToMedia>> {
        self.sender.clone()
    }

    /// Same as [`MediaClient::send_raw`] (M0 name).
    pub fn send(&self, msg: RendererToMedia) -> bool {
        self.send_raw(msg)
    }

    fn send_cmd(&self, key: PlayerKey, cmd: Command, params: &LoadParams) -> bool {
        let msg = match cmd {
            Command::Load { load, play, .. } if params.stream.is_some() => {
                RendererToMedia::LoadStream {
                    key,
                    load,
                    tracks: params.stream.clone().unwrap_or_default(),
                    video: params.video,
                    play,
                }
            }
            Command::StreamTracks { load, tracks } => {
                RendererToMedia::StreamTracks { key, load, tracks }
            }
            Command::Load {
                load,
                url,
                preload,
                play,
            } => RendererToMedia::Load {
                key,
                load,
                url,
                cors: params.cors,
                origin: params.origin.clone(),
                referrer: params.referrer.clone(),
                preload,
                video: params.video,
                play,
                mse: params.mse,
                csp: params.csp.clone(),
            },
            Command::Reset => RendererToMedia::Reset { key },
            Command::Play => RendererToMedia::Play { key },
            Command::Pause => RendererToMedia::Pause { key },
            Command::Seek(seconds) => RendererToMedia::Seek { key, seconds },
            Command::Volume(volume, muted) => RendererToMedia::SetVolume {
                key,
                volume: volume.clamp(0.0, 1.0),
                muted,
            },
            Command::Rate(rate, preserves_pitch) => RendererToMedia::SetRate {
                key,
                rate: rate.clamp(0.0, 16.0),
                preserves_pitch,
            },
            Command::Preload(preload) => RendererToMedia::SetPreload { key, preload },
            Command::Loop(looping) => RendererToMedia::SetLoop { key, looping },
            Command::GrabFrame(request) => RendererToMedia::GrabFrame { key, request },
            Command::WatchFrames(watch) => RendererToMedia::WatchFrames { key, watch },
            Command::Mse { load, cmd } => RendererToMedia::Mse { key, load, cmd },
            Command::DecodeAudio {
                request,
                bytes,
                last,
            } => RendererToMedia::DecodeAudio {
                key,
                request,
                bytes,
                last,
            },
            Command::Job { job, cmd } => RendererToMedia::Job { key, job, cmd },
        };
        // Commands the media process would reject (an over-long URL) are
        // not sent at all: the element's load then never progresses, as
        // for a resource that does not answer.
        msg.validate().is_ok() && self.send_raw(msg)
    }

    /// Sends element `element`'s command to its player. Returns the
    /// request to send to the browser when the element needs a player.
    pub fn command(
        &mut self,
        element: u64,
        cmd: Command,
        params: &LoadParams,
    ) -> Option<MediaRequest> {
        match self.slots.get_mut(&element) {
            Some(Slot::Ready(key)) => {
                let key = *key;
                self.send_cmd(key, cmd, params);
                None
            }
            // A frame grab is for the frame shown now: not queued.
            Some(Slot::Requested { .. }) if matches!(cmd, Command::GrabFrame(_)) => None,
            Some(Slot::Requested { queue, .. }) => {
                queue.push((cmd, params.clone()));
                None
            }
            Some(Slot::Refused) => None,
            None => {
                // Commands before a load are only state; no player yet.
                if !matches!(
                    cmd,
                    Command::Load { .. } | Command::DecodeAudio { .. } | Command::Job { .. }
                ) {
                    return None;
                }
                let (request, msg) = self.create_player();
                self.element_requests.insert(request);
                self.slots.insert(
                    element,
                    Slot::Requested {
                        request,
                        queue: vec![(cmd, params.clone())],
                    },
                );
                Some(msg)
            }
        }
    }

    /// Element `element` is gone: the request to end its player, if it has
    /// one.
    pub fn destroy(&mut self, element: u64) -> Option<MediaRequest> {
        match self.slots.remove(&element)? {
            Slot::Ready(key) => Some(self.destroy_player(key)),
            // A player created later is destroyed when it arrives
            // (`ClientNotice::Destroy`).
            Slot::Requested { .. } => None,
            Slot::Refused => None,
        }
    }

    /// The element whose player sent `msg`, if the message is valid and
    /// the key ours.
    pub fn element_of(&self, msg: &MediaToRenderer) -> Option<u64> {
        msg.validate().ok()?;
        self.by_key.get(&msg.key).copied()
    }

    /// The next event from the media process, if one is queued (without a
    /// forwarder).
    pub fn try_recv(&self) -> Option<MediaToRenderer> {
        self.link
            .as_ref()
            .and_then(|l| l.receiver.try_recv().ok().flatten())
    }

    /// Waits up to `timeout` for the next event (without a forwarder).
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<MediaToRenderer> {
        self.link
            .as_ref()
            .and_then(|l| l.receiver.recv_timeout(timeout).ok().flatten())
    }

    /// Drops the link (the media process then exits).
    pub fn disconnect(&mut self) {
        self.link = None;
        self.sender = None;
        self.keys.clear();
        self.by_key.clear();
        self.slots.clear();
    }

    /// Elements with a player or a pending one.
    pub fn elements(&self) -> usize {
        self.slots.len()
    }
}
