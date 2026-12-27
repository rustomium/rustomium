//! Progressive download of a media resource in the media process
//! (docs/design-media.md §6): Range requests through the process's
//! site-locked network connection, flow control driven by how far ahead
//! of the decoder the download is, seeking by a new Range request, and an
//! honest account of what is buffered.
//!
//! A [`NetSource`] is the decoder's view (`Read + Seek`, a symphonia
//! `MediaSource`); a fetch thread fills the shared byte store. Reads block
//! until their bytes arrive, the download fails, or the player interrupts
//! them ([`SourceHandle::interrupt`]: a seek, a new load or the player's
//! end), which makes the read fail with `ErrorKind::Interrupted`.
//!
//! Rules from HTML/Fetch: the first request carries `Range: bytes=0-`; a
//! `206` must start where asked; a server ignoring ranges (`200`) is
//! followed from the start, discarding bytes up to the wanted position;
//! once a resource's responses were CORS-same-origin, an opaque range
//! response for it is a network error (and the other way round); range
//! requests bypass the HTTP cache (D15).

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustomium_net::protocol::ResponseType;
use rustomium_net::{
    CredentialsMode, Destination, FetchControl, FetchEvent, FetchRequest, NetClient, NetError,
    RequestMode,
};

use crate::protocol::{CorsMode, Preload};

/// Most bytes kept in memory per resource; older data behind the read
/// position is dropped beyond this (and fetched again if needed).
pub const MAX_CACHED_BYTES: u64 = 64 * 1024 * 1024;
/// A resource up to this size is kept whole once read: dropping a part
/// would download it again at every round of a looping video.
const KEEP_WHOLE: u64 = 2 * MAX_CACHED_BYTES;
/// The downloaded bytes are kept in pieces of this size (at multiples of
/// it): data behind the read position can be dropped, and a growing
/// download is neither copied nor given twice its size.
const PIECE: u64 = 1024 * 1024;
/// Smallest credit grant (fewer round trips to the network service).
const MIN_GRANT: u64 = 64 * 1024;
/// How far ahead to download before the bit rate is known.
const DEFAULT_AHEAD: u64 = 2 * 1024 * 1024;
/// Seconds of media to download ahead of playback once the bit rate is
/// known (`preload=auto`).
const AHEAD_SECONDS: f64 = 30.0;
/// Bounds of the download-ahead window.
const MIN_AHEAD: u64 = 256 * 1024;
const MAX_AHEAD: u64 = 16 * 1024 * 1024;
/// With `preload=metadata`, how far beyond the read position to fetch.
const METADATA_AHEAD: u64 = 64 * 1024;
/// A read this close ahead of the running download waits for it instead
/// of starting a new request.
const NEAR: u64 = 512 * 1024;
/// No data for this long while the download should progress: `stalled`.
pub const STALL_AFTER: Duration = Duration::from_secs(3);
/// A request paused this long (nothing plays, or what does has enough) is
/// ended: it occupies a connection the page may need, and servers close
/// idle ones. The download goes on with a new Range request.
const HOLD_PAUSED: Duration = Duration::from_secs(20);
/// `progress` events at most this often.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(350);
/// Waiting threads wake at least this often (every awaited change
/// notifies; this only bounds the cost of a missed one).
const SAFETY_WAKE: Duration = Duration::from_secs(5);

/// What the fetch thread reports to the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceEvent {
    /// The response head arrived (`mime`: the `Content-Type` essence).
    Head {
        /// The MIME essence, if any.
        mime: Option<String>,
    },
    /// New bytes arrived (at most every [`PROGRESS_EVERY`]).
    Progress,
    /// The download paused: enough is buffered (flow control or preload).
    Suspended,
    /// No data for [`STALL_AFTER`] although the download should run.
    Stalled,
    /// The whole resource is downloaded.
    Complete,
    /// The download failed.
    Failed(SourceError),
}

/// Why a download failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The server answered with an error status, or with something that is
    /// not this resource (`MEDIA_ERR_SRC_NOT_SUPPORTED` before metadata).
    Status(u16),
    /// A network failure (`MEDIA_ERR_NETWORK`).
    Network(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::Status(s) => write!(f, "HTTP status {s}"),
            SourceError::Network(m) => f.write_str(m),
        }
    }
}

/// Where to fetch from and how.
#[derive(Debug, Clone)]
pub struct SourceConfig {
    /// The absolute URL.
    pub url: String,
    /// The element's `crossorigin` state.
    pub cors: CorsMode,
    /// The document's origin (ASCII serialization).
    pub origin: String,
    /// The `Referer`, if any.
    pub referrer: Option<String>,
    /// `Destination::Audio` or `Destination::Video`.
    pub destination: Destination,
    /// What its redirects are checked against (Content Security Policy).
    pub csp: Option<Box<rustomium_csp::Guard>>,
}

#[derive(Debug)]
struct Active {
    /// Absolute position of the next body byte.
    pos: u64,
    /// Credit granted up to this absolute position.
    granted_to: u64,
    /// Bytes to drop before `pos` reaches the wanted start (a server that
    /// ignored the range).
    discard_until: u64,
    control: Option<FetchControl>,
    last_data: Instant,
    stalled: bool,
    /// Paused (out of credit) since then.
    suspended: Option<Instant>,
}

#[derive(Debug)]
struct State {
    /// Downloaded bytes: non-overlapping runs by start offset, each within
    /// one [`PIECE`].
    runs: BTreeMap<u64, Vec<u8>>,
    /// Everything up to here was downloaded and dropped again.
    dropped_to: u64,
    total: Option<u64>,
    ranges: bool,
    /// The response type of the first response (`true`: opaque).
    opaque: Option<bool>,
    mime: Option<String>,
    active: Option<Active>,
    /// The position the fetch thread should (re)start from.
    restart: Option<u64>,
    /// The running request was ended after a long pause (see
    /// [`HOLD_PAUSED`]).
    parked: bool,
    started: bool,
    complete: bool,
    error: Option<SourceError>,
    interrupt: bool,
    closed: bool,
    read_pos: u64,
    preload: Preload,
    bytes_per_second: Option<f64>,
    /// The decoder is open: it may seek anywhere, also without ranges
    /// (see [`SourceHandle::decoder_opened`]).
    rewindable: bool,
}

impl State {
    fn cached_bytes(&self) -> u64 {
        self.runs.values().map(|r| r.len() as u64).sum()
    }

    /// The run containing `pos`, as (start, bytes).
    fn run_at(&self, pos: u64) -> Option<(u64, &Vec<u8>)> {
        let (&start, run) = self.runs.range(..=pos).next_back()?;
        (pos < start + run.len() as u64).then_some((start, run))
    }

    /// The byte ranges held, `[start, end)`.
    fn buffered(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (&start, run) in &self.runs {
            let end = start + run.len() as u64;
            match out.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => out.push((start, end)),
            }
        }
        out
    }

    /// End of the contiguous data from `pos` (pos itself if none).
    fn contiguous_end(&self, pos: u64) -> u64 {
        let mut end = pos;
        while let Some((start, run)) = self.run_at(end) {
            let e = start + run.len() as u64;
            if e <= end {
                break;
            }
            end = e;
        }
        end
    }

    fn store(&mut self, mut at: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = PIECE - at % PIECE;
            let (now, later) = bytes.split_at(bytes.len().min(room as usize));
            self.store_piece(at, now);
            at += now.len() as u64;
            bytes = later;
        }
        self.evict();
    }

    /// Stores bytes that lie within one piece.
    fn store_piece(&mut self, at: u64, bytes: &[u8]) {
        let end = at + bytes.len() as u64;
        let first = at - at % PIECE;
        let last = (first + PIECE - 1).min(end);
        // Every run of the piece overlapping or touching [at, end] merges
        // into one; where data overlaps, the copy already stored is kept.
        let touching: Vec<u64> = self
            .runs
            .range(first..=last)
            .filter(|(s, r)| **s + r.len() as u64 >= at)
            .map(|(s, _)| *s)
            .collect();
        let mut start = at;
        let mut merged: Vec<u8> = Vec::new();
        let mut placed = false;
        for s in touching {
            let Some(run) = self.runs.remove(&s) else {
                continue;
            };
            if !placed && s > at {
                merged.extend_from_slice(bytes);
                placed = true;
            }
            if merged.is_empty() {
                start = s;
                merged = run;
            } else {
                let cur_end = start + merged.len() as u64;
                let run_end = s + run.len() as u64;
                if run_end > cur_end {
                    let from = (cur_end.saturating_sub(s)) as usize;
                    merged.extend_from_slice(&run[from.min(run.len())..]);
                }
            }
            if !placed {
                let cur_end = start + merged.len() as u64;
                if end > cur_end {
                    let from = (cur_end - at) as usize;
                    merged.extend_from_slice(&bytes[from..]);
                }
                placed = true;
            }
        }
        if !placed {
            // (The rest of the piece usually follows.)
            let rest = first + PIECE - at;
            let known = self.total.map_or(rest, |t| t.saturating_sub(at).min(rest));
            merged.reserve_exact(bytes.len().max(known as usize));
            merged.extend_from_slice(bytes);
        }
        self.runs.insert(start, merged);
    }

    /// Drops data far behind the read position when over the memory cap.
    /// (Only what the server can send again: it answers ranges.)
    fn evict(&mut self) {
        if !self.ranges || self.total.is_some_and(|t| t <= KEEP_WHOLE) {
            return;
        }
        let mut cached = self.cached_bytes();
        while cached > MAX_CACHED_BYTES {
            let Some((&start, run)) = self.runs.iter().next() else {
                return;
            };
            let end = start + run.len() as u64;
            if end + MAX_AHEAD > self.read_pos {
                return;
            }
            cached -= end - start;
            if start <= self.dropped_to {
                self.dropped_to = self.dropped_to.max(end);
            }
            self.runs.remove(&start);
        }
    }

    /// How far ahead of the read position to download.
    fn ahead(&self) -> u64 {
        match self.preload {
            Preload::None => 0,
            Preload::Metadata => METADATA_AHEAD,
            Preload::Auto => match self.bytes_per_second {
                Some(bps) if bps.is_finite() && bps > 0.0 => {
                    ((bps * AHEAD_SECONDS) as u64).clamp(MIN_AHEAD, MAX_AHEAD)
                }
                _ => DEFAULT_AHEAD,
            },
        }
    }

    /// The credit to grant the running fetch now, if any.
    fn grant(&mut self) -> Option<(FetchControl, u64)> {
        let ahead = self.ahead();
        let total = self.total;
        let read = self.read_pos;
        let ranges = self.ranges;
        let a = self.active.as_mut()?;
        // A paused download goes on once half of what was ahead is read,
        // not for every few bytes.
        if a.suspended.is_some() && a.pos.saturating_sub(read) > ahead / 2 {
            return None;
        }
        // The window starts at the read position: a download that does not
        // wait for it fetches, and keeps, resources of any length whole.
        // Without ranges it does run on: a connection lost in a pause
        // could only be made up for from the start.
        let from = if ranges { read } else { read.max(a.pos) };
        let mut want = from.saturating_add(ahead);
        // A read waiting at or just after the download position needs
        // its bytes whatever the preload.
        if read >= a.pos {
            want = want.max(read + MIN_GRANT);
        }
        if let Some(t) = total {
            want = want.min(t);
        }
        if want <= a.granted_to || want - a.granted_to < MIN_GRANT.min(want - a.pos.min(want)) {
            return None;
        }
        let bytes = want - a.granted_to;
        a.granted_to = want;
        a.suspended = None;
        a.control.clone().map(|c| (c, bytes))
    }

    /// Where to go on downloading when no request runs although playback
    /// will need more than is here (one was ended in a pause or lost).
    fn refill(&self) -> Option<u64> {
        if !self.ranges
            || self.active.is_some()
            || self.restart.is_some()
            || self.complete
            || self.closed
            || self.error.is_some()
            || self.preload != Preload::Auto
        {
            return None;
        }
        let end = self.contiguous_end(self.read_pos);
        // (With nothing at the read position, the read itself asks.)
        (end > self.read_pos
            && end - self.read_pos <= self.ahead() / 2
            && self.total.is_some_and(|t| end < t))
        .then_some(end)
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn grant(&self, st: &mut State) {
        if let Some((control, bytes)) = st.grant() {
            control.grant_credit(bytes);
        }
        if let Some(from) = st.refill() {
            st.restart = Some(from);
            self.cv.notify_all();
        }
    }
}

/// The player's handle on a download.
#[derive(Clone)]
pub struct SourceHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for SourceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceHandle").finish_non_exhaustive()
    }
}

/// Starts downloading `config` with `net`; `notify` receives the download's
/// events (from the fetch thread). Returns the player's handle and the
/// decoder's reader.
pub fn open(
    net: NetClient,
    config: SourceConfig,
    preload: Preload,
    notify: Box<dyn Fn(SourceEvent) + Send>,
) -> (SourceHandle, NetSource) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            runs: BTreeMap::new(),
            dropped_to: 0,
            total: None,
            ranges: false,
            opaque: None,
            mime: None,
            active: None,
            restart: Some(0),
            parked: false,
            started: false,
            complete: false,
            error: None,
            interrupt: false,
            closed: false,
            read_pos: 0,
            preload,
            bytes_per_second: None,
            rewindable: false,
        }),
        cv: Condvar::new(),
    });
    let s = shared.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-media-fetch".into())
        .spawn(move || fetch_thread(&s, &net, &config, &*notify));
    (
        SourceHandle {
            shared: shared.clone(),
        },
        NetSource { shared, pos: 0 },
    )
}

impl SourceHandle {
    /// Makes blocked and future reads fail with `Interrupted` until
    /// [`SourceHandle::resume`].
    pub fn interrupt(&self) {
        self.shared.lock().interrupt = true;
        self.shared.cv.notify_all();
    }

    /// Lets reads proceed again.
    pub fn resume(&self) {
        self.shared.lock().interrupt = false;
    }

    /// The decoder has opened the resource: from now on its reader is
    /// seekable even without range support, so a seek behind the bytes
    /// already read works (from the bytes kept, or by downloading again
    /// from the start) instead of failing as a forward-only stream. Before
    /// this the reader is seekable only with ranges or once complete, so
    /// opening never reads from the end of a resource it cannot fetch out
    /// of order (trailing metadata probes).
    pub fn decoder_opened(&self) {
        self.shared.lock().rewindable = true;
    }

    /// Changes how much to download ahead.
    pub fn set_preload(&self, preload: Preload) {
        let mut st = self.shared.lock();
        if st.preload != preload {
            st.preload = preload;
            self.shared.grant(&mut st);
            drop(st);
            self.shared.cv.notify_all();
        }
    }

    /// Tells the source the resource's average bit rate (bytes per second
    /// of media), so it can download a time window ahead.
    pub fn set_bytes_per_second(&self, bps: f64) {
        let mut st = self.shared.lock();
        st.bytes_per_second = Some(bps);
        self.shared.grant(&mut st);
    }

    /// The total length, if known.
    pub fn total(&self) -> Option<u64> {
        self.shared.lock().total
    }

    /// Whether the decoder may seek anywhere: the server supports ranges,
    /// or the whole resource is here.
    pub fn seekable(&self) -> bool {
        let st = self.shared.lock();
        st.ranges || st.complete
    }

    /// The MIME essence of the response.
    pub fn mime(&self) -> Option<String> {
        self.shared.lock().mime.clone()
    }

    /// Byte ranges downloaded, `[start, end)`.
    pub fn buffered(&self) -> Vec<(u64, u64)> {
        self.shared.lock().buffered()
    }

    /// Whether a paused request is held that [`check_stall`] ends in time.
    pub fn holds_paused(&self) -> bool {
        let st = self.shared.lock();
        st.ranges && !st.parked && st.active.as_ref().is_some_and(|a| a.suspended.is_some())
    }

    /// Whether the whole resource is downloaded.
    pub fn complete(&self) -> bool {
        self.shared.lock().complete
    }

    /// Another reader of the same download, from the start (the bytes
    /// already here are shared). Use one reader at a time: the download
    /// follows the reads.
    pub fn reader(&self) -> NetSource {
        NetSource {
            shared: self.shared.clone(),
            pos: 0,
        }
    }

    /// Stops the download for good.
    pub fn close(&self) {
        let mut st = self.shared.lock();
        st.closed = true;
        st.interrupt = true;
        if let Some(c) = st.active.as_ref().and_then(|a| a.control.clone()) {
            c.cancel();
        }
        drop(st);
        self.shared.cv.notify_all();
    }
}

/// The decoder's reader.
pub struct NetSource {
    shared: Arc<Shared>,
    pos: u64,
}

impl std::fmt::Debug for NetSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetSource")
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, crate::decode::INTERRUPTED)
}

impl Read for NetSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let shared = self.shared.clone();
        let mut st = shared.lock();
        st.read_pos = self.pos;
        loop {
            if st.interrupt || st.closed {
                return Err(interrupted());
            }
            if let Some((start, run)) = st.run_at(self.pos) {
                let off = (self.pos - start) as usize;
                let n = buf.len().min(run.len() - off);
                buf[..n].copy_from_slice(&run[off..off + n]);
                self.pos += n as u64;
                st.read_pos = self.pos;
                shared.grant(&mut st);
                return Ok(n);
            }
            if st.total.is_some_and(|t| self.pos >= t) {
                return Ok(0);
            }
            if st.complete && st.total.is_none() {
                // Everything there is was downloaded (no length known).
                return Ok(0);
            }
            if let Some(e) = &st.error {
                return Err(io::Error::other(e.to_string()));
            }
            // The bytes are not here: wait for the running download if it
            // will reach them soon, else ask for a new range.
            let pos = self.pos;
            let near = st
                .active
                .as_ref()
                .is_some_and(|a| a.pos <= pos && pos < a.pos + NEAR);
            let restart_pending = st.restart.is_some();
            if !near && !restart_pending && (st.ranges || pos == 0 || st.active.is_none()) {
                let from = if st.ranges { pos } else { 0 };
                st.restart = Some(from);
                if let Some(c) = st.active.as_ref().and_then(|a| a.control.clone()) {
                    c.cancel();
                }
                shared.cv.notify_all();
            } else if !near && !st.ranges && st.active.as_ref().is_some_and(|a| a.pos > pos) {
                // No ranges and the data is behind the download: start
                // over from the beginning.
                st.restart = Some(0);
                if let Some(c) = st.active.as_ref().and_then(|a| a.control.clone()) {
                    c.cancel();
                }
                shared.cv.notify_all();
            }
            shared.grant(&mut st);
            // Every change a read waits for notifies; the timeout is only a
            // safety net (an idle reader costs nothing).
            st = shared
                .cv
                .wait_timeout(st, SAFETY_WAKE)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl Seek for NetSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let total = self.shared.lock().total;
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => total
                .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "length unknown"))?
                .checked_add_signed(d),
        };
        let new =
            new.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        self.pos = new;
        Ok(new)
    }
}

impl symphonia::core::io::MediaSource for NetSource {
    fn is_seekable(&self) -> bool {
        let st = self.shared.lock();
        st.ranges || st.rewindable || (st.complete && st.total.is_some())
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared.lock().total
    }
}

/// Parses `Content-Range: bytes a-b/total` into `(a, total)`.
fn content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.trim().split_once('-')?;
    let a: u64 = a.trim().parse().ok()?;
    let b: u64 = b.trim().parse().ok()?;
    if b < a {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => {
            let t: u64 = t.parse().ok()?;
            if t <= b {
                return None;
            }
            Some(t)
        }
    };
    Some((a, total))
}

fn request(config: &SourceConfig, from: u64) -> FetchRequest {
    let mut r = FetchRequest::get(config.url.clone())
        .with_destination(config.destination)
        .with_header("Range", &format!("bytes={from}-"))
        .with_cache(rustomium_net::CacheMode::NoStore)
        .with_credit(0)
        .with_csp(config.csp.clone());
    if !config.origin.is_empty() {
        r.origin = Some(config.origin.clone());
    }
    r.referrer = config.referrer.clone();
    match config.cors {
        CorsMode::NoCors => {
            r.mode = RequestMode::NoCors;
            r.credentials = CredentialsMode::Include;
        }
        CorsMode::Anonymous => {
            r.mode = RequestMode::Cors;
            r.credentials = CredentialsMode::SameOrigin;
        }
        CorsMode::UseCredentials => {
            r.mode = RequestMode::Cors;
            r.credentials = CredentialsMode::Include;
        }
    }
    r
}

fn fail(shared: &Shared, notify: &dyn Fn(SourceEvent), error: SourceError) {
    let mut st = shared.lock();
    st.active = None;
    st.error = Some(error.clone());
    drop(st);
    shared.cv.notify_all();
    notify(SourceEvent::Failed(error));
}

fn fetch_thread(
    shared: &Shared,
    net: &NetClient,
    config: &SourceConfig,
    notify: &dyn Fn(SourceEvent),
) {
    let mut last_progress = Instant::now() - PROGRESS_EVERY;
    loop {
        // Wait for work: a (re)start position, and a preload that allows
        // fetching.
        let from = {
            let mut st = shared.lock();
            loop {
                if st.closed {
                    return;
                }
                let allowed = st.preload != Preload::None || st.read_pos > 0 || st.started;
                if allowed && let Some(p) = st.restart.take() {
                    break p;
                }
                st = shared
                    .cv
                    .wait_timeout(st, SAFETY_WAKE)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        };
        let mut handle = net.start(request(config, from));
        {
            let mut st = shared.lock();
            st.started = true;
            st.parked = false;
            st.error = None;
            st.active = Some(Active {
                pos: from,
                granted_to: from,
                discard_until: from,
                control: Some(handle.control()),
                last_data: Instant::now(),
                stalled: false,
                suspended: None,
            });
            shared.grant(&mut st);
        }
        let watchdog = Instant::now();
        loop {
            let event = handle.blocking_next_event();
            let mut st = shared.lock();
            if st.closed {
                return;
            }
            // Superseded (a read wanted another range and canceled us).
            if st.restart.is_some() && !matches!(event, Some(FetchEvent::Body(_))) {
                st.active = None;
                break;
            }
            // Ended in a pause, or lost after it delivered something: a
            // new range request goes on from there when playback needs it.
            let lost = matches!(event, Some(FetchEvent::Failed(_)))
                && st.ranges
                && !st.interrupt
                && st.active.as_ref().is_some_and(|a| a.pos > from);
            if (st.parked && !matches!(event, Some(FetchEvent::Body(_)))) || lost {
                st.active = None;
                st.parked = false;
                shared.grant(&mut st);
                drop(st);
                shared.cv.notify_all();
                break;
            }
            match event {
                Some(FetchEvent::Timing(_)) => {}
                Some(FetchEvent::Head(head)) => {
                    let opaque = head.response_type == ResponseType::Opaque;
                    if *st.opaque.get_or_insert(opaque) != opaque {
                        drop(st);
                        fail(
                            shared,
                            notify,
                            SourceError::Network("mixed CORS and opaque range responses".into()),
                        );
                        return;
                    }
                    let mime = head.headers.get("content-type").map(|ct| {
                        ct.split(';')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase()
                    });
                    match head.status {
                        206 => {
                            let parsed = head
                                .headers
                                .get("content-range")
                                .and_then(|v| content_range(&v));
                            match parsed {
                                Some((start, total)) if start == from => {
                                    st.ranges = true;
                                    if total.is_some() {
                                        st.total = total;
                                    }
                                }
                                _ => {
                                    drop(st);
                                    fail(
                                        shared,
                                        notify,
                                        SourceError::Network("invalid Content-Range".into()),
                                    );
                                    return;
                                }
                            }
                        }
                        200 => {
                            // The whole resource from the start: no ranges.
                            st.ranges = false;
                            if head.headers.get("content-encoding").is_none() {
                                st.total = head
                                    .headers
                                    .get("content-length")
                                    .and_then(|v| v.trim().parse().ok());
                            }
                            if let Some(a) = st.active.as_mut() {
                                a.discard_until = from;
                                a.pos = 0;
                                a.granted_to = 0;
                            }
                            shared.grant(&mut st);
                        }
                        // Fetch's opaque filtered responses hide the status.
                        0 if opaque => {}
                        status => {
                            drop(st);
                            fail(shared, notify, SourceError::Status(status));
                            return;
                        }
                    }
                    st.mime = mime.clone().filter(|m| !m.is_empty());
                    drop(st);
                    shared.cv.notify_all();
                    notify(SourceEvent::Head { mime });
                }
                Some(FetchEvent::Body(chunk)) => {
                    let Some(a) = st.active.as_mut() else { break };
                    a.last_data = Instant::now();
                    a.stalled = false;
                    let at = a.pos;
                    a.pos += chunk.len() as u64;
                    let skip = a.discard_until.saturating_sub(at).min(chunk.len() as u64) as usize;
                    st.store(at + skip as u64, &chunk[skip..]);
                    shared.grant(&mut st);
                    // Out of credit: the download pauses (`suspend`) until
                    // playback needs more.
                    let total = st.total;
                    let suspended = st.active.as_mut().is_some_and(|a| {
                        let out = a.pos >= a.granted_to
                            && total.is_none_or(|t| a.pos < t)
                            && a.suspended.is_none();
                        if out {
                            a.suspended = Some(Instant::now());
                        }
                        out
                    });
                    drop(st);
                    shared.cv.notify_all();
                    if suspended {
                        notify(SourceEvent::Suspended);
                    }
                    if last_progress.elapsed() >= PROGRESS_EVERY {
                        last_progress = Instant::now();
                        notify(SourceEvent::Progress);
                    }
                }
                Some(FetchEvent::Done) | None => {
                    let reached = st.active.as_ref().map_or(0, |a| a.pos);
                    st.active = None;
                    if st.total.is_none() || st.total.is_some_and(|t| reached >= t) {
                        st.total.get_or_insert(reached);
                        let total = st.total.unwrap_or(reached);
                        st.complete = st.contiguous_end(st.dropped_to) >= total;
                    }
                    let complete = st.complete;
                    drop(st);
                    shared.cv.notify_all();
                    notify(SourceEvent::Progress);
                    if complete {
                        notify(SourceEvent::Complete);
                    }
                    break;
                }
                Some(FetchEvent::Failed(e)) => {
                    if matches!(e, NetError::ServiceUnavailable | NetError::Cancelled)
                        && (st.restart.is_some() || st.interrupt)
                    {
                        st.active = None;
                        break;
                    }
                    drop(st);
                    let _ = watchdog;
                    fail(shared, notify, SourceError::Network(e.to_string()));
                    return;
                }
            }
        }
    }
}

/// Watches the running download for stalls and suspension; the player
/// calls it from its own timer (`notify` as for [`open`]).
pub fn check_stall(handle: &SourceHandle, notify: &dyn Fn(SourceEvent)) {
    let mut st = handle.shared.lock();
    let ahead = st.ahead();
    let read = st.read_pos;
    if st.ranges
        && !st.parked
        && let Some(a) = &st.active
        && a.suspended.is_some_and(|t| t.elapsed() >= HOLD_PAUSED)
        && let Some(control) = a.control.clone()
    {
        st.parked = true;
        control.cancel();
        return;
    }
    let Some(a) = st.active.as_mut() else {
        return;
    };
    let starved = a.granted_to > a.pos;
    if starved {
        if !a.stalled && a.last_data.elapsed() >= STALL_AFTER {
            a.stalled = true;
            drop(st);
            notify(SourceEvent::Stalled);
        }
    } else if a.suspended.is_none() && a.pos >= read.saturating_add(ahead) {
        a.suspended = Some(Instant::now());
        drop(st);
        notify(SourceEvent::Suspended);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ranges_are_parsed_strictly() {
        assert_eq!(content_range("bytes 0-99/1000"), Some((0, Some(1000))));
        assert_eq!(content_range("bytes 500-999/*"), Some((500, None)));
        assert_eq!(content_range("bytes 5-4/10"), None);
        assert_eq!(content_range("bytes 0-99/99"), None);
        assert_eq!(content_range("items 0-1/2"), None);
        assert_eq!(content_range("bytes x-1/2"), None);
    }

    fn state() -> State {
        State {
            runs: BTreeMap::new(),
            dropped_to: 0,
            total: None,
            ranges: true,
            opaque: None,
            mime: None,
            active: None,
            restart: None,
            parked: false,
            started: false,
            complete: false,
            error: None,
            interrupt: false,
            closed: false,
            read_pos: 0,
            preload: Preload::Auto,
            bytes_per_second: None,
            rewindable: false,
        }
    }

    #[test]
    fn runs_merge_and_overlaps_keep_the_first_copy() {
        let mut st = state();
        st.store(0, &[1, 2, 3]);
        st.store(3, &[4, 5]);
        assert_eq!(st.runs.len(), 1);
        st.store(10, &[9; 4]);
        assert_eq!(st.runs.len(), 2);
        assert_eq!(st.contiguous_end(0), 5);
        // Bridges the gap: one run again.
        st.store(4, &[0, 6, 7, 8, 8, 8, 9]);
        assert_eq!(st.runs.len(), 1);
        assert_eq!(st.runs[&0][..6], [1, 2, 3, 4, 5, 6]);
        assert_eq!(st.contiguous_end(2), 14);
        assert!(st.run_at(14).is_none());
    }

    #[test]
    fn a_long_download_keeps_what_is_near_the_read_position() {
        const MIB: u64 = 1024 * 1024;
        let data = |at: u64| -> Vec<u8> { (at..at + 300_000).map(|i| (i / 1000) as u8).collect() };
        let play = |total: u64, ranges: bool| {
            let mut st = state();
            st.total = Some(total);
            st.ranges = ranges;
            let mut at = 0;
            while at < 150 * MIB {
                st.store(at, &data(at));
                at += 300_000;
                st.read_pos = at.saturating_sub(MIB);
            }
            (st, at)
        };
        let (st, end) = play(400 * MIB, true);
        assert!(st.cached_bytes() <= MAX_CACHED_BYTES + PIECE);
        // One range, up to the last byte, without holes.
        assert_eq!(st.buffered(), [(st.dropped_to, end)]);
        assert_eq!(st.contiguous_end(st.dropped_to), end);
        for pos in [st.dropped_to, end - 40 * MIB - 1, end - 1] {
            let (start, run) = st.run_at(pos).unwrap();
            assert_eq!(run[(pos - start) as usize], (pos / 1000) as u8);
        }
        // No run has more room than its piece.
        assert!(st.runs.values().all(|r| r.capacity() as u64 <= PIECE));
        // A server without ranges could only send it all again, and a
        // resource that is not much larger than the cache is kept whole.
        assert_eq!(play(400 * MIB, false).0.dropped_to, 0);
        assert_eq!(play(KEEP_WHOLE, true).0.dropped_to, 0);
    }

    #[test]
    fn credit_follows_the_read_position() {
        let mut st = state();
        st.total = Some(100 * 1024 * 1024);
        st.active = Some(Active {
            pos: 0,
            granted_to: 0,
            discard_until: 0,
            control: None,
            last_data: Instant::now(),
            stalled: false,
            suspended: None,
        });
        assert!(st.grant().is_none(), "no control, nothing sent");
        assert_eq!(st.active.as_ref().unwrap().granted_to, DEFAULT_AHEAD);
        st.bytes_per_second = Some(16_000.0);
        st.read_pos = 0;
        st.active.as_mut().unwrap().granted_to = 0;
        let _ = st.grant();
        assert_eq!(
            st.active.as_ref().unwrap().granted_to,
            MIN_AHEAD.max(480_000)
        );
        st.preload = Preload::Metadata;
        st.active.as_mut().unwrap().granted_to = 0;
        let _ = st.grant();
        assert_eq!(st.active.as_ref().unwrap().granted_to, METADATA_AHEAD);
    }

    #[test]
    fn the_download_waits_for_the_read_position() {
        const MIB: u64 = 1024 * 1024;
        let mut st = state();
        st.total = Some(400 * MIB);
        // 1 MB/s: 16 MiB ahead at most.
        st.bytes_per_second = Some(1_000_000.0);
        let active = |pos| {
            Some(Active {
                pos,
                granted_to: pos,
                discard_until: 0,
                control: None,
                last_data: Instant::now(),
                stalled: false,
                suspended: None,
            })
        };
        let granted = |st: &mut State| {
            let _ = st.grant();
            st.active.as_ref().unwrap().granted_to
        };
        st.active = active(0);
        assert_eq!(granted(&mut st), MAX_AHEAD);
        // Everything granted arrived: no more until half of it is read.
        st.active = active(MAX_AHEAD);
        assert_eq!(granted(&mut st), MAX_AHEAD);
        st.active.as_mut().unwrap().suspended = Some(Instant::now());
        st.read_pos = 4 * MIB;
        assert_eq!(granted(&mut st), MAX_AHEAD);
        st.read_pos = 8 * MIB;
        assert_eq!(granted(&mut st), 24 * MIB);
        // A server without ranges is not made to wait.
        st.ranges = false;
        st.active = active(MAX_AHEAD);
        assert_eq!(granted(&mut st), 32 * MIB);
        // Without a running request, a new one follows on what is here.
        st.ranges = true;
        st.active = None;
        st.store(0, &vec![0; 10 * MIB as usize]);
        st.read_pos = 0;
        assert_eq!(st.refill(), None);
        st.read_pos = 3 * MIB;
        assert_eq!(st.refill(), Some(10 * MIB));
        st.preload = Preload::Metadata;
        assert_eq!(st.refill(), None);
    }
}
