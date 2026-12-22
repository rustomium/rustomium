//! Media elements playing remote WebRTC tracks and screen captures in WPT
//! runs (`video.srcObject = remoteStream`): players in a media "process" on a
//! thread of this process, brokered by a [`MediaHost`] as the browser
//! brokers a renderer's, so `loadedmetadata`, `resize`, `timeupdate` and
//! `drawImage(video)` see the frames that arrived over RTP.
//!
//! Only loads whose tracks are all remote or screen captures get a player;
//! other loads (URLs, camera and microphone tracks) are not taken, as
//! before (the WPT server is not reachable from the media process's
//! network connection). Screen captures are handed to the players' media
//! process as the browser hands a renderer's (their rings have a reader
//! there and one in the page's in-process senders).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rustomium_ipc::ProcessLauncher;
use rustomium_media::client::{ClientNotice, LoadParams};
use rustomium_media::element::Command;
use rustomium_media::protocol::{
    GrabbedFrame, MediaReply, MediaToRenderer, PlayerEvent, StreamTrack, TrackSource,
};
use rustomium_media::{HostConfig, LaunchMedia, MediaClient, MediaHost, RendererPort};
use rustomium_net::{NetClient, SiteLock};
use rustomium_script::Page;

/// A player's news for the page.
pub(crate) enum ToPage {
    /// Element `.0`'s player is now `.1` (0: none).
    Player(u64, u64),
    Refused(Vec<u64>),
    Lost(Vec<u64>),
    /// An event of element `.0`'s load `.1`.
    Event(u64, u64, PlayerEvent),
}

/// Applies the players' news to `page`; returns whether there was any.
pub(crate) fn deliver(page: &mut Page, news: Vec<ToPage>) -> bool {
    let any = !news.is_empty();
    for n in news {
        match n {
            ToPage::Player(e, k) => page.media_player(e, k),
            ToPage::Refused(list) => page.media_players_refused(&list),
            ToPage::Lost(list) => page.media_players_lost(&list),
            ToPage::Event(e, load, event) => page.deliver_media_event(e, load, event),
        }
    }
    any
}

/// How long a load may wait for its metadata while the virtual clock
/// waits for it (real time).
const LOAD_WAIT: Duration = Duration::from_secs(10);

/// The players of one test page.
pub(crate) struct WptPlayers {
    client: MediaClient,
    host: MediaHost,
    replies: mpsc::Receiver<MediaReply>,
    /// Events read while waiting for a frame grab, for the next pump.
    stash: VecDeque<MediaToRenderer>,
    /// The elements that commanded a player.
    elements: std::collections::HashSet<u64>,
    /// The player key the page knows for each element.
    known: HashMap<u64, u64>,
    /// Loads waiting for their metadata (the clock waits), by element.
    loading: HashMap<u64, Instant>,
    /// Elements whose players were refused or lost, for the page.
    refused: Vec<u64>,
    lost: Vec<u64>,
    /// Capture sources handed to the media process.
    captures: std::collections::HashSet<u64>,
}

impl std::fmt::Debug for WptPlayers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WptPlayers")
            .field("players", &self.known.len())
            .finish_non_exhaustive()
    }
}

/// Whether a load is one this module plays: a `MediaStream` whose tracks
/// are all remote or `playable` capture sources. A stream without tracks
/// is one too: remote tracks the transport has not named yet join it
/// later.
pub(crate) fn takes(cmd: &Command, params: &LoadParams, playable: impl Fn(u64) -> bool) -> bool {
    let playable = |t: &StreamTrack| match t.source {
        TrackSource::Remote(_) => true,
        TrackSource::Capture(s) => playable(s),
    };
    match cmd {
        Command::Load { .. } => params
            .stream
            .as_ref()
            .is_some_and(|t| t.iter().all(playable)),
        Command::StreamTracks { tracks, .. } => tracks.iter().all(playable),
        _ => true,
    }
}

impl WptPlayers {
    /// Players for a page whose site lock is `lock`; the media process
    /// gets its connection from `net`.
    pub(crate) fn new(net: &NetClient, lock: SiteLock) -> WptPlayers {
        let launch: LaunchMedia = Arc::new(|| {
            rustomium_ipc::ThreadLauncher::default().launch(
                rustomium_ipc::ProcessKind::Utility,
                rustomium_media::media_process_main,
            )
        });
        let (tx, replies) = mpsc::channel();
        let tx = Mutex::new(tx);
        let host = MediaHost::new(
            HostConfig {
                lock,
                group: 1,
                idle_exit: Duration::ZERO,
            },
            launch,
            Some(net.clone()),
            RendererPort {
                transferer: rustomium_ipc::os::Transferer::local(),
                deliver: Box::new(move |r| {
                    let _ = tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .send(r);
                }),
                terminate: Box::new(|reason| {
                    eprintln!("xtask: wpt media violation: {reason}");
                }),
            },
            None,
        );
        WptPlayers {
            client: MediaClient::new(),
            host,
            replies,
            stash: VecDeque::new(),
            elements: std::collections::HashSet::new(),
            known: HashMap::new(),
            loading: HashMap::new(),
            refused: Vec::new(),
            lost: Vec::new(),
            captures: std::collections::HashSet::new(),
        }
    }

    /// Hands capture source `source` to the media process (once).
    pub(crate) fn add_capture(
        &mut self,
        source: u64,
        ring: &rustomium_ipc::os::SharedMemory,
        layout: rustomium_media::capture::SourceRing,
    ) {
        if self.captures.insert(source)
            && let Err(e) = self.host.add_capture_source(source, ring.clone(), layout)
        {
            eprintln!("xtask: wpt media: capture source {source}: {e}");
        }
    }

    /// Capture source `source` ended.
    pub(crate) fn remove_capture(&mut self, source: u64) {
        if self.captures.remove(&source) {
            self.host.remove_capture_source(source);
        }
    }

    /// Element `element`'s command for its player.
    pub(crate) fn command(&mut self, element: u64, cmd: Command, params: &LoadParams) {
        self.elements.insert(element);
        // (A stream without tracks has nothing to wait for.)
        let waits = match &cmd {
            Command::Load { .. } => params.stream.as_ref().is_some_and(|t| !t.is_empty()),
            Command::StreamTracks { tracks, .. } => !tracks.is_empty(),
            _ => false,
        };
        if waits {
            self.loading.insert(element, Instant::now());
        }
        if let Some(request) = self.client.command(element, cmd, params)
            && self.host.handle(request).is_err()
        {
            self.refused.push(element);
        }
        self.replies();
    }

    /// Element `element` is gone.
    pub(crate) fn destroy(&mut self, element: u64) {
        self.elements.remove(&element);
        self.loading.remove(&element);
        self.known.remove(&element);
        if let Some(request) = self.client.destroy(element) {
            let _ = self.host.handle(request);
        }
    }

    /// Follows the host's replies (players created, the link).
    fn replies(&mut self) {
        while let Ok(reply) = self.replies.try_recv() {
            match self.client.reply(&reply) {
                Some(ClientNotice::Refused(e)) => self.refused.push(e),
                Some(ClientNotice::Lost(list, _)) => self.lost.extend(list),
                Some(ClientNotice::Destroy(r)) => {
                    let _ = self.host.handle(r);
                }
                None => {}
            }
        }
    }

    /// Element `element`'s current frame (`drawImage(video)`), waiting at
    /// most `timeout`.
    pub(crate) fn grab_frame(
        &mut self,
        element: u64,
        request: u64,
        timeout: Duration,
    ) -> Option<(u64, Option<GrabbedFrame>)> {
        self.replies();
        let key = self.client.player_of(element)?;
        if !self
            .client
            .send_raw(rustomium_media::protocol::RendererToMedia::GrabFrame { key, request })
        {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let msg = self.client.recv_timeout(left)?;
            match &msg.event {
                PlayerEvent::FrameGrab { request: r, frame } if msg.key == key && *r == request => {
                    return Some((msg.load, frame.clone()));
                }
                _ => self.stash.push_back(msg),
            }
        }
    }

    /// What the players said since the last call, for the page (taken
    /// out so that the page's scripts may command players meanwhile).
    pub(crate) fn take(&mut self) -> Vec<ToPage> {
        self.replies();
        let mut out = Vec::new();
        // Players that arrived or went (a `<video>` paints its player's).
        for &element in &self.elements {
            let key = self.client.player_of(element).map_or(0, |k| k.0);
            if self.known.get(&element).copied().unwrap_or(0) != key {
                self.known.insert(element, key);
                out.push(ToPage::Player(element, key));
            }
        }
        let refused = std::mem::take(&mut self.refused);
        if !refused.is_empty() {
            for e in &refused {
                self.loading.remove(e);
            }
            out.push(ToPage::Refused(refused));
        }
        let lost = std::mem::take(&mut self.lost);
        if !lost.is_empty() {
            for e in &lost {
                self.loading.remove(e);
            }
            out.push(ToPage::Lost(lost));
        }
        while let Some(msg) = self.stash.pop_front().or_else(|| self.client.try_recv()) {
            let Some(element) = self.client.element_of(&msg) else {
                continue;
            };
            if matches!(
                msg.event,
                PlayerEvent::Metadata { .. } | PlayerEvent::Error { .. }
            ) {
                self.loading.remove(&element);
            }
            out.push(ToPage::Event(element, msg.load, msg.event));
        }
        out
    }

    /// Whether a load still waits for its metadata (the virtual clock
    /// waits for the real-time media).
    pub(crate) fn busy(&self) -> bool {
        self.loading.values().any(|t| t.elapsed() < LOAD_WAIT)
    }
}

impl Drop for WptPlayers {
    fn drop(&mut self) {
        self.client.disconnect();
        self.host.shutdown();
    }
}

/// The players of the current page, created on first use.
#[derive(Debug, Default)]
pub(crate) struct Players(RefCell<Option<WptPlayers>>);

impl Players {
    pub(crate) fn with<R>(
        &self,
        create: impl FnOnce() -> Option<WptPlayers>,
        f: impl FnOnce(&mut WptPlayers) -> R,
    ) -> Option<R> {
        let mut p = self.0.borrow_mut();
        if p.is_none() {
            *p = create();
        }
        p.as_mut().map(f)
    }

    pub(crate) fn existing<R>(&self, f: impl FnOnce(&mut WptPlayers) -> R) -> Option<R> {
        self.0.borrow_mut().as_mut().map(f)
    }
}
