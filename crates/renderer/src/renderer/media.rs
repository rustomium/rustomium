//! Media elements (docs/design-media.md, milestone M1): the renderer moves
//! the page's player commands to its media process (asking the browser
//! for players first) and the players' events back to the page.
//!
//! Playback itself does not involve the renderer: the media process
//! decodes and the browser's audio service plays, so a hidden page's
//! audio keeps going while its timers are throttled; the events arrive as
//! ordinary messages, not timers. A `<video>` paints a video item naming
//! its player (M2), which the browser's compositor fills with frames: the
//! renderer tells the page each element's player key, and tells the
//! players when the page is hidden (they stop decoding video, §7).
//!
//! `drawImage(video)` is synchronous in scripts while the frame lives in
//! the media process: the page keeps the last grabbed frame per video and
//! refreshes it with ordinary (asynchronous) grabs, and when it has no
//! current frame it asks through [`grab_frame_blocking`], which sends a
//! `GrabFrame` and waits a bounded time for the answer. The answer is
//! taken off the media link by the forwarder thread ([`GrabBroker`]), so
//! the wait never depends on this thread and cannot deadlock.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_ipc::Validate;
use rustomium_media::client::{ClientNotice, DECODER};
use rustomium_media::protocol::{
    GrabbedFrame, MAX_DECODE_CHUNK, MediaReply, MediaRequest, MediaToRenderer, PlayerEvent,
    PlayerKey, RendererToMedia,
};
use rustomium_media::ring::pcm::PcmRingWriter;

use super::Renderer;
use crate::protocol::FromRenderer;
use crate::view::MediaOp;

/// Environment variable: `no-user-gesture-required` lets media play with
/// sound without a user gesture (tests, WPT); anything else keeps the
/// default policy (D13).
pub const AUTOPLAY_POLICY_ENV: &str = "RUSTOMIUM_AUTOPLAY_POLICY";

/// Whether the autoplay policy is turned off for this renderer.
pub(crate) fn autoplay_unrestricted() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var(AUTOPLAY_POLICY_ENV).is_ok_and(|v| v == "no-user-gesture-required")
    })
}

/// Blocking frame grabs: the renderer thread waits here for an answer
/// that the media link's forwarder thread hands over.
#[derive(Default)]
pub(crate) struct GrabBroker {
    state: Mutex<GrabState>,
    answered: Condvar,
}

#[derive(Default)]
struct GrabState {
    /// The grab being waited for: player and request id.
    waiting: Option<(PlayerKey, u64)>,
    /// Its answer: load id and frame.
    answer: Option<(u64, Option<GrabbedFrame>)>,
    /// Commands to the media process (`None`: no link).
    sender: Option<rustomium_ipc::Sender<RendererToMedia>>,
    /// Player keys by element.
    keys: HashMap<u64, PlayerKey>,
}

impl GrabBroker {
    fn lock(&self) -> std::sync::MutexGuard<'_, GrabState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// On the forwarder thread: takes `msg` if it answers the grab being
    /// waited for (everything else goes to the event loop).
    pub(crate) fn intercept(&self, msg: &MediaToRenderer) -> bool {
        let PlayerEvent::FrameGrab { request, frame } = &msg.event else {
            return false;
        };
        let mut st = self.lock();
        if st.waiting != Some((msg.key, *request)) || msg.validate().is_err() {
            return false;
        }
        st.waiting = None;
        st.answer = Some((msg.load, frame.clone()));
        self.answered.notify_all();
        true
    }

    fn grab(
        &self,
        element: u64,
        request: u64,
        timeout: Duration,
    ) -> Option<(u64, Option<GrabbedFrame>)> {
        let mut st = self.lock();
        let key = *st.keys.get(&element)?;
        let sent = st
            .sender
            .as_ref()
            .is_some_and(|s| s.send(RendererToMedia::GrabFrame { key, request }).is_ok());
        if !sent {
            return None;
        }
        st.waiting = Some((key, request));
        st.answer = None;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(a) = st.answer.take() {
                return Some(a);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // A late answer goes to the event loop like any event.
                st.waiting = None;
                return None;
            }
            st = self
                .answered
                .wait_timeout(st, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

thread_local! {
    /// This renderer thread's grab broker.
    static GRABS: RefCell<Option<Arc<GrabBroker>>> = const { RefCell::new(None) };
}

/// Installs this renderer thread's grab broker (the forwarder of media
/// events gets the same one).
pub(crate) fn install_grab_broker(broker: Arc<GrabBroker>) {
    GRABS.with(|g| *g.borrow_mut() = Some(broker));
}

fn with_broker(f: impl FnOnce(&GrabBroker)) {
    GRABS.with(|g| {
        if let Some(b) = g.borrow().as_ref() {
            f(b);
        }
    });
}

/// Element `element`'s current video frame, waiting at most `timeout`
/// (see the module documentation).
pub(crate) fn grab_frame_blocking(
    element: u64,
    request: u64,
    timeout: Duration,
) -> Option<(u64, Option<GrabbedFrame>)> {
    let broker = GRABS.with(|g| g.borrow().clone())?;
    broker.grab(element, request, timeout)
}

/// `decodeAudioData` files on their way to and back from the media
/// process: the decoded chunks are collected on the media link's
/// forwarder thread and handed to the page's callback there.
#[derive(Default)]
pub(crate) struct DecodeBroker {
    pending: Mutex<HashMap<u64, PendingDecode>>,
}

struct PendingDecode {
    done: rustomium_bindings::webaudio::DecodeDone,
    channels: Vec<Vec<f32>>,
    rate: f32,
}

impl DecodeBroker {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, PendingDecode>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// On the forwarder thread: takes decoded audio.
    pub(crate) fn intercept(&self, msg: &MediaToRenderer) -> bool {
        let PlayerEvent::AudioDecoded {
            request,
            format,
            samples,
            last,
            error,
        } = &msg.event
        else {
            return false;
        };
        if msg.validate().is_err() {
            return true;
        }
        let mut pending = self.lock();
        let Some(p) = pending.get_mut(request) else {
            return true;
        };
        if error.is_none() {
            let n = format.channels.max(1) as usize;
            if p.channels.len() != n {
                p.channels = vec![Vec::new(); n];
            }
            p.rate = format.sample_rate as f32;
            for frame in samples.chunks_exact(n) {
                for (c, v) in frame.iter().enumerate() {
                    p.channels[c].push(*v);
                }
            }
        }
        if *last && let Some(p) = pending.remove(request) {
            drop(pending);
            let result = match error {
                Some(e) => Err(e.clone()),
                None => Ok(rustomium_bindings::webaudio::AudioData {
                    channels: p.channels,
                    sample_rate: p.rate,
                }),
            };
            (p.done)(result);
        }
        true
    }

    /// Every pending decode fails (no media process).
    fn fail_all(&self, why: &str) {
        let all: Vec<PendingDecode> = self.lock().drain().map(|(_, p)| p).collect();
        for p in all {
            (p.done)(Err(why.to_owned()));
        }
    }
}

thread_local! {
    static DECODES: RefCell<Option<Arc<DecodeBroker>>> = const { RefCell::new(None) };
    /// `AudioContext` outputs asked for: request -> where the ring goes.
    static OUTPUTS: RefCell<HashMap<u64, rustomium_bindings::webaudio::OutputDone>> =
        RefCell::new(HashMap::new());
    static NEXT_AUDIO_REQUEST: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

thread_local! {
    /// Captured media elements (`createMediaElementSource()`): element ->
    /// where its player's PCM rings go.
    static CAPTURES: RefCell<HashMap<u64, rustomium_bindings::webaudio::CaptureSink>> =
        RefCell::new(HashMap::new());
}

/// Routes element `element`'s audio to `sink` from now on.
pub(crate) fn register_capture(element: u64, sink: rustomium_bindings::webaudio::CaptureSink) {
    CAPTURES.with(|c| c.borrow_mut().insert(element, sink));
}

fn captured(element: u64) -> bool {
    CAPTURES.with(|c| c.borrow().contains_key(&element))
}

fn next_audio_request() -> u64 {
    NEXT_AUDIO_REQUEST.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    })
}

/// Installs this renderer thread's decode broker.
pub(crate) fn install_decode_broker(broker: Arc<DecodeBroker>) {
    DECODES.with(|d| *d.borrow_mut() = Some(broker));
}

/// Remembers where an output's ring goes; returns its request id.
pub(crate) fn register_audio_output(done: rustomium_bindings::webaudio::OutputDone) -> u64 {
    let request = next_audio_request();
    OUTPUTS.with(|o| o.borrow_mut().insert(request, done));
    request
}

/// Remembers a decode's callback; returns its request id (`Err`: no
/// decode broker on this thread).
pub(crate) fn register_decode(
    done: rustomium_bindings::webaudio::DecodeDone,
) -> Result<u64, rustomium_bindings::webaudio::DecodeDone> {
    let Some(broker) = DECODES.with(|d| d.borrow().clone()) else {
        return Err(done);
    };
    let request = next_audio_request();
    broker.lock().insert(
        request,
        PendingDecode {
            done,
            channels: Vec::new(),
            rate: 0.0,
        },
    );
    Ok(request)
}

fn fail_decodes(why: &str) {
    if let Some(b) = DECODES.with(|d| d.borrow().clone()) {
        b.fail_all(why);
    }
    if let Some(j) = job_broker() {
        j.fail_all(why);
    }
}

/// Media jobs (recordings) of this renderer's page and workers: they run
/// in the media process, through the renderer's decoder player. Commands
/// come from any of the renderer's threads (queued here; the renderer
/// loop is woken to send them); events are taken off the media link by
/// the forwarder thread and go to the job's sink.
pub(crate) struct JobBroker {
    state: Mutex<JobState>,
    wake: Mutex<std::sync::mpsc::Sender<crate::loader::Event>>,
}

#[derive(Default)]
struct JobState {
    next: u64,
    sinks: HashMap<u64, rustomium_bindings::mediajobs::JobSink>,
    queue: Vec<(u64, rustomium_media::jobs::JobCommand)>,
}

impl std::fmt::Debug for JobBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobBroker").finish_non_exhaustive()
    }
}

/// Most jobs of one renderer at once (the media process's limit).
const MAX_RENDERER_JOBS: usize = 256;

impl JobBroker {
    pub(crate) fn new(wake: std::sync::mpsc::Sender<crate::loader::Event>) -> Self {
        JobBroker {
            state: Mutex::new(JobState::default()),
            wake: Mutex::new(wake),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JobState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// On the forwarder thread: takes job events.
    pub(crate) fn intercept(&self, msg: &MediaToRenderer) -> bool {
        let PlayerEvent::Job { job, event } = &msg.event else {
            return false;
        };
        if msg.validate().is_err() {
            return true;
        }
        let sink = self.lock().sinks.get(job).cloned();
        if let Some(sink) = sink {
            sink(event.clone());
        }
        true
    }

    /// The queued commands (on the renderer thread).
    fn take(&self) -> Vec<(u64, rustomium_media::jobs::JobCommand)> {
        std::mem::take(&mut self.lock().queue)
    }

    /// Every job fails (no media process).
    fn fail_all(&self, why: &str) {
        let sinks: Vec<_> = self.lock().sinks.values().cloned().collect();
        for sink in sinks {
            sink(rustomium_media::jobs::JobEvent::Error {
                name: "NotSupportedError".into(),
                message: why.into(),
            });
        }
    }
}

impl rustomium_bindings::mediajobs::MediaJobs for JobBroker {
    fn start(&self, sink: rustomium_bindings::mediajobs::JobSink) -> Option<u64> {
        let mut st = self.lock();
        if st.sinks.len() >= MAX_RENDERER_JOBS {
            return None;
        }
        st.next += 1;
        let job = st.next;
        st.sinks.insert(job, sink);
        Some(job)
    }

    fn command(&self, job: u64, cmd: rustomium_media::jobs::JobCommand) {
        {
            let mut st = self.lock();
            if !st.sinks.contains_key(&job) {
                return;
            }
            if matches!(cmd, rustomium_media::jobs::JobCommand::Close) {
                st.sinks.remove(&job);
            }
            st.queue.push((job, cmd));
        }
        let _ = self
            .wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(crate::loader::Event::MediaJobs);
    }
}

thread_local! {
    static JOBS: RefCell<Option<Arc<JobBroker>>> = const { RefCell::new(None) };
}

/// Installs this renderer thread's job broker.
pub(crate) fn install_job_broker(broker: Arc<JobBroker>) {
    JOBS.with(|j| *j.borrow_mut() = Some(broker));
}

/// This renderer thread's job broker.
pub(crate) fn job_broker() -> Option<Arc<JobBroker>> {
    JOBS.with(|j| j.borrow().clone())
}

/// The media elements of the current document (renderer-wide ids).
#[derive(Debug, Default)]
pub(super) struct MediaState {
    elements: HashSet<u64>,
    /// Sender commands waiting for the media process's link.
    sends: Vec<RendererToMedia>,
    /// The player key each element's page knows (absent: none).
    keys: HashMap<u64, u64>,
    /// The player shown in a window of its own: also while the page is
    /// hidden.
    in_window: Option<u64>,
}

impl MediaState {
    /// Whether the page has no players.
    pub(super) fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }
}

impl Renderer {
    /// Routes the page's queued player commands.
    pub(super) fn send_media(&mut self) {
        // Media jobs, from the page and its workers.
        if let Some(jobs) = job_broker() {
            for (job, cmd) in jobs.take() {
                let cmd = rustomium_media::element::Command::Job { job, cmd };
                if let Some(r) = self.media.command(DECODER, cmd, &Default::default()) {
                    self.send(FromRenderer::Media(r));
                }
            }
        }
        let Some(doc) = self.doc.as_ref() else { return };
        let ops = std::mem::take(&mut doc.outbox.borrow_mut().media);
        for op in ops {
            let request = match op {
                MediaOp::Command(element, cmd, params) => {
                    self.media_state.elements.insert(element);
                    self.media.command(element, cmd, &params)
                }
                MediaOp::Destroy(element) => {
                    with_broker(|b| {
                        b.lock().keys.remove(&element);
                    });
                    self.media_state.elements.remove(&element);
                    self.media_state.keys.remove(&element);
                    self.media.destroy(element)
                }
                MediaOp::Capture(element) => self
                    .media
                    .player_of(element)
                    .map(|key| MediaRequest::CaptureAudio { key }),
                MediaOp::Send(cmd) => {
                    // The link exists once a capture source was granted
                    // (the browser starts the media process for it).
                    // Live audio is dropped, not queued.
                    if !self.media.send_raw(cmd.clone())
                        && self.media_state.sends.len() < 1024
                        && !matches!(
                            cmd,
                            rustomium_media::protocol::RendererToMedia::SourceAudio { .. }
                                | rustomium_media::protocol::RendererToMedia::SourceVideo { .. }
                        )
                    {
                        self.media_state.sends.push(cmd);
                    }
                    None
                }
                MediaOp::AudioOutput(request, format) => {
                    Some(MediaRequest::CreateAudioOutput { request, format })
                }
                MediaOp::AudioOutputClosed(request) => {
                    OUTPUTS.with(|o| o.borrow_mut().remove(&request));
                    Some(MediaRequest::DestroyAudioOutput { request })
                }
                MediaOp::DecodeAudio(request, bytes) => {
                    // Through the renderer's decoder player, in chunks.
                    let mut chunks: Vec<&[u8]> = bytes.chunks(MAX_DECODE_CHUNK).collect();
                    if chunks.is_empty() {
                        chunks.push(&[]);
                    }
                    let n = chunks.len();
                    let mut ask = None;
                    for (i, c) in chunks.into_iter().enumerate() {
                        let cmd = rustomium_media::element::Command::DecodeAudio {
                            request,
                            bytes: c.to_vec(),
                            last: i + 1 == n,
                        };
                        let r = self.media.command(DECODER, cmd, &Default::default());
                        ask = ask.or(r);
                    }
                    ask
                }
            };
            if let Some(r) = request {
                self.send(FromRenderer::Media(r));
            }
        }
    }

    /// Tells the page about players that arrived or went (a `<video>`
    /// paints its player's frames) and a hidden page's new players that
    /// they are hidden.
    fn sync_players(&mut self) -> bool {
        let mut changed = Vec::new();
        for &element in &self.media_state.elements {
            let key = self.media.player_of(element).map_or(0, |k| k.0);
            let known = self.media_state.keys.get(&element).copied().unwrap_or(0);
            if key != known {
                changed.push((element, key));
            }
        }
        if changed.is_empty() {
            return false;
        }
        with_broker(|b| {
            let mut st = b.lock();
            for &(element, key) in &changed {
                if key == 0 {
                    st.keys.remove(&element);
                } else {
                    st.keys.insert(element, PlayerKey(key));
                }
            }
        });
        for &(element, key) in &changed {
            if key == 0 {
                self.media_state.keys.remove(&element);
            } else {
                self.media_state.keys.insert(element, key);
                // A captured element's new player is captured too.
                if captured(element) {
                    self.send(FromRenderer::Media(MediaRequest::CaptureAudio {
                        key: PlayerKey(key),
                    }));
                }
                if self.hidden && self.media_state.in_window != Some(key) {
                    self.media.send_raw(RendererToMedia::SetVisible {
                        key: rustomium_media::protocol::PlayerKey(key),
                        visible: false,
                    });
                }
            }
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| {
                for (element, key) in changed {
                    p.media_player(element, key);
                }
            });
            doc.dirty = true;
        }
        true
    }

    /// The page was hidden or shown: hidden players stop decoding video
    /// (audio goes on) and resume from the current position when shown.
    pub(super) fn media_visibility(&mut self, visible: bool) {
        for &key in self.media_state.keys.values() {
            self.media.send_raw(RendererToMedia::SetVisible {
                key: rustomium_media::protocol::PlayerKey(key),
                visible: visible || self.media_state.in_window == Some(key),
            });
        }
    }

    /// The player shown in a window of its own (Picture-in-Picture) now.
    pub(super) fn media_in_window(&mut self, player: Option<u64>) {
        if self.media_state.in_window != player {
            self.media_state.in_window = player;
            if self.hidden {
                self.media_visibility(false);
            }
        }
    }

    /// The previous document's players end with it.
    pub(super) fn media_new_document(&mut self) {
        self.media_state.keys.clear();
        self.media_state.in_window = None;
        with_broker(|b| b.lock().keys.clear());
        for element in std::mem::take(&mut self.media_state.elements) {
            if let Some(r) = self.media.destroy(element) {
                self.send(FromRenderer::Media(r));
            }
        }
    }

    /// A player's event.
    pub(super) fn media_event(&mut self, msg: rustomium_media::MediaToRenderer) {
        let Some(element) = self.media.element_of(&msg) else {
            return;
        };
        if !self.media_state.elements.contains(&element) {
            return;
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.deliver_media_event(element, msg.load, msg.event));
            doc.dirty = true;
            doc.after_script();
        }
        self.process_outbox();
    }

    /// The browser's media broker answered.
    pub(super) fn media_reply(&mut self, reply: &MediaReply) {
        match reply {
            MediaReply::AudioOutput {
                request,
                ring,
                latency_us,
            } => {
                let done = OUTPUTS.with(|o| o.borrow_mut().remove(request));
                if let Some(done) = done
                    && let Some(writer) = rustomium_ipc::os::SharedMemory::claim(*ring)
                        .ok()
                        .and_then(|shm| PcmRingWriter::open(shm).ok())
                {
                    let layout = writer.layout();
                    let ring_latency =
                        f64::from(layout.capacity) / f64::from(layout.format.sample_rate.max(1));
                    done(writer, *latency_us as f64 / 1e6 + ring_latency);
                }
                return;
            }
            MediaReply::AudioOutputRefused { request } => {
                OUTPUTS.with(|o| o.borrow_mut().remove(request));
                return;
            }
            MediaReply::CapturedAudio { key, ring } => {
                let sink = self
                    .media
                    .element_of_key(*key)
                    .and_then(|e| CAPTURES.with(|c| c.borrow().get(&e).cloned()));
                if let Some(sink) = sink
                    && let Ok(shm) = rustomium_ipc::os::SharedMemory::claim(*ring)
                    && let Ok(header) =
                        shm.read(0, rustomium_media::ring::pcm::HEADER_SIZE.min(shm.len()))
                    && let Ok(layout) =
                        rustomium_media::ring::pcm::PcmLayout::parse(&header, shm.len())
                    && let Ok(reader) = rustomium_media::ring::pcm::PcmRingReader::new(shm, layout)
                {
                    sink(reader);
                }
                return;
            }
            _ => {}
        }
        let notice = self.media.reply(reply);
        match &notice {
            Some(ClientNotice::Refused(DECODER)) => fail_decodes("no media process"),
            Some(ClientNotice::Lost(list, _)) if list.contains(&DECODER) => {
                fail_decodes("the media process ended");
            }
            _ => {}
        }
        let sender = self.media.sender();
        with_broker(|b| b.lock().sender = sender);
        if self.media.is_connected() {
            for cmd in std::mem::take(&mut self.media_state.sends) {
                self.media.send_raw(cmd);
            }
        }
        let synced = self.sync_players();
        let (lost, refused) = match notice {
            None => {
                if synced {
                    self.process_outbox();
                }
                return;
            }
            Some(ClientNotice::Destroy(r)) => {
                self.send(FromRenderer::Media(r));
                return;
            }
            Some(ClientNotice::Refused(e)) => (vec![e], true),
            Some(ClientNotice::Lost(list, _)) => (list, false),
        };
        let lost: Vec<u64> = lost
            .into_iter()
            .filter(|e| self.media_state.elements.contains(e))
            .collect();
        if lost.is_empty() {
            return;
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| {
                if refused {
                    p.media_players_refused(&lost);
                } else {
                    p.media_players_lost(&lost);
                }
            });
            doc.dirty = true;
            doc.after_script();
        }
        self.process_outbox();
    }
}
