//! Media Source Extensions in the media process
//! (<https://w3c.github.io/media-source/>, docs/design-media.md §4–§6,
//! milestone M3).
//!
//! The page's `MediaSource`/`SourceBuffer` objects live in the renderer;
//! every byte they append comes here ([`crate::protocol::MseCommand`]), so
//! untrusted media is parsed only in the sandboxed media process (D1):
//!
//! - [`stream`]: the byte-stream parsers, WebM (`webm`) and ISO BMFF
//!   (`fmp4`): incremental, resumable at any byte, bounded, emitting
//!   initialization segments and coded frames.
//! - [`buffer`]: a source buffer's coded frame processing (timestamp
//!   offset, `sequence` mode, append windows, discontinuities, random
//!   access points, overlap removal), its track buffers, range removal and
//!   eviction under a quota.
//! - [`MediaSourceEngine`]: the media source (its buffers, duration and
//!   end of stream) answering each command with an
//!   [`MseReport`] for the renderer, which
//!   keeps the script-visible state (`buffered`, `updating`, events).
//! - [`MseDemuxer`]: the [`Demuxer`] the player's A/V pipeline reads:
//!   frames of the played tracks in decode order across source buffers,
//!   blocking (interruptibly) while the data the playback position needs
//!   has not been appended yet, positioned by seeks that wait the same way.
//!
//! Support checks (`MediaSource.isTypeSupported()`, `canPlayType()`,
//! `MediaCapabilities`) are in [`support`], shared with the renderer.

pub mod buffer;
mod fmp4;
mod ranges;
pub mod stream;
pub mod support;
mod webm;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use buffer::{Context, Peek, SourceBuffer};

use crate::demux::{Container, DemuxError, Demuxer, Packet, TrackInfo, TrackKind};
use crate::protocol::{
    EndOfStreamError, MAX_RANGES, MAX_SOURCE_BUFFERS, MseCommand, MseReport, SourceBufferReport,
};

pub(crate) use ranges::micros;
pub use support::is_type_supported;

/// Slack the parsers' pending buffers allow over
/// [`stream::MAX_PENDING`] (one append chunk).
pub(crate) const MAX_SLACK: usize = crate::protocol::MAX_APPEND_CHUNK;

/// What a reader finds across tracks ([`MediaSourceEngine::next_packet`]).
#[derive(Debug)]
pub enum Next {
    /// The next frame in decode order.
    Packet(Packet),
    /// The data the playback position needs is not appended yet.
    Wait,
    /// Nothing more: the media source ended.
    End,
}

/// A media source: its source buffers, duration and end of stream.
#[derive(Debug)]
pub struct MediaSourceEngine {
    buffers: Vec<SourceBuffer>,
    duration: f64,
    ended: bool,
    next_track: u64,
    /// Bytes of appends still coming in chunks: (buffer, seq).
    appending: Option<(u32, u64)>,
    /// An append that failed: its later chunks are dropped.
    failed: Option<(u32, u64)>,
    /// `endOfStream(error)` was called.
    pub error: Option<EndOfStreamError>,
    /// `setLiveSeekableRange()` (seconds).
    pub live_seekable: Option<(f64, f64)>,
}

impl Default for MediaSourceEngine {
    fn default() -> Self {
        MediaSourceEngine {
            buffers: Vec::new(),
            duration: f64::NAN,
            ended: false,
            next_track: 0,
            appending: None,
            failed: None,
            error: None,
            live_seekable: None,
        }
    }
}

impl MediaSourceEngine {
    /// A media source without buffers (`readyState` "open").
    pub fn new() -> MediaSourceEngine {
        MediaSourceEngine::default()
    }

    /// `MediaSource.duration` (NaN until set or the first initialization
    /// segment).
    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// `endOfStream()` was called (and nothing appended since).
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Every source buffer received its first initialization segment
    /// (the element reaches `HAVE_METADATA`).
    pub fn initialized(&self) -> bool {
        !self.buffers.is_empty() && self.buffers.iter().all(|b| b.initialized)
    }

    fn buffer(&mut self, id: u32) -> Option<&mut SourceBuffer> {
        self.buffers.iter_mut().find(|b| b.id == id)
    }

    /// Runs one command; `current_us` is the playback position (for
    /// eviction). Returns the report for the renderer (`None` for an
    /// append chunk that is not the last).
    pub fn command(&mut self, cmd: MseCommand, current_us: i64) -> Option<MseReport> {
        let mut done = None;
        let mut error = None;
        let mut cx_duration = self.duration;
        let mut cx_next = self.next_track;
        match cmd {
            MseCommand::AddSourceBuffer { id, mime } => {
                if self.buffers.len() < MAX_SOURCE_BUFFERS
                    && !self.buffers.iter().any(|b| b.id == id)
                    && let Some(b) = SourceBuffer::new(id, &mime)
                {
                    self.buffers.push(b);
                }
            }
            MseCommand::RemoveSourceBuffer { id } => self.buffers.retain(|b| b.id != id),
            MseCommand::Append {
                id,
                seq,
                data,
                last,
            } => {
                self.ended = false;
                if self.failed == Some((id, seq)) {
                    if last {
                        self.failed = None;
                        // The failure was answered already.
                    }
                    return None;
                }
                let first = self.appending != Some((id, seq));
                self.appending = (!last).then_some((id, seq));
                let mut cx = Context {
                    duration: &mut cx_duration,
                    next_track: &mut cx_next,
                };
                let result = match self.buffers.iter_mut().find(|b| b.id == id) {
                    Some(b) => {
                        if first {
                            b.evict(current_us, data.len());
                        }
                        b.append(&data, &mut cx)
                    }
                    None => Err("no such source buffer".into()),
                };
                match result {
                    Ok(()) if !last => {
                        self.duration = cx_duration;
                        self.next_track = cx_next;
                        return None;
                    }
                    Ok(()) => done = Some((id, seq)),
                    Err(e) => {
                        if !last {
                            self.failed = Some((id, seq));
                            self.appending = None;
                        }
                        done = Some((id, seq));
                        error = Some(e);
                    }
                }
            }
            MseCommand::Abort { id } => {
                if self.appending.is_some_and(|(b, _)| b == id) {
                    self.appending = None;
                }
                let mut cx = Context {
                    duration: &mut cx_duration,
                    next_track: &mut cx_next,
                };
                if let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) {
                    b.reset_parser(&mut cx);
                }
            }
            MseCommand::Remove {
                id,
                seq,
                start,
                end,
            } => {
                self.ended = false;
                if let Some(b) = self.buffer(id) {
                    b.remove(ranges::micros(start), ranges::micros(end));
                }
                done = Some((id, seq));
            }
            MseCommand::SetMode { id, mode } => {
                if let Some(b) = self.buffer(id) {
                    b.set_mode(mode);
                }
            }
            MseCommand::SetTimestampOffset { id, offset } => {
                if let Some(b) = self.buffer(id) {
                    b.set_timestamp_offset(offset);
                }
            }
            MseCommand::SetAppendWindow { id, start, end } => {
                if let Some(b) = self.buffer(id) {
                    b.window = (ranges::micros(start), ranges::micros(end));
                }
            }
            MseCommand::ChangeType { id, mime } => {
                let mut cx = Context {
                    duration: &mut cx_duration,
                    next_track: &mut cx_next,
                };
                if let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) {
                    b.change_type(&mime, &mut cx);
                }
            }
            MseCommand::SetDuration { duration, seq } => {
                cx_duration = duration;
                done = Some((u32::MAX, seq));
            }
            MseCommand::EndOfStream(e) => {
                self.ended = true;
                self.error = e;
                if e.is_none() {
                    // The duration becomes the highest end buffered.
                    let highest = self
                        .buffers
                        .iter_mut()
                        .filter_map(SourceBuffer::highest_end)
                        .max();
                    if let Some(h) = highest {
                        cx_duration = ranges::secs(h);
                    }
                }
            }
            MseCommand::LiveSeekable(r) => self.live_seekable = r,
        }
        self.duration = cx_duration;
        self.next_track = cx_next;
        Some(self.report(done, error, current_us))
    }

    /// The state for the renderer.
    pub fn report(
        &mut self,
        done: Option<(u32, u64)>,
        error: Option<String>,
        current_us: i64,
    ) -> MseReport {
        let ended = self.ended;
        let buffers = self
            .buffers
            .iter_mut()
            .map(|b| {
                let r = b.buffered(ended);
                SourceBufferReport {
                    id: b.id,
                    ranges: ranges::to_secs(&r, MAX_RANGES),
                    timestamp_offset: if b.timestamp_offset.is_finite() {
                        b.timestamp_offset
                    } else {
                        0.0
                    },
                    bytes: b.bytes() as u64,
                    evictable: b.evictable(current_us) as u64,
                    quota: b.quota as u64,
                    initialized: b.initialized,
                    highest_end: b.highest_end().map_or(0.0, |h| ranges::secs(h).max(0.0)),
                }
            })
            .collect();
        MseReport {
            done,
            error: error.map(|e| e.chars().take(512).collect()),
            duration: self.duration,
            buffers,
        }
    }

    /// `HTMLMediaElement.buffered`: the intersection of every source
    /// buffer's ranges (seconds).
    pub fn buffered(&mut self) -> Vec<(f64, f64)> {
        let ended = self.ended;
        let mut out: Option<ranges::Ranges> = None;
        for b in &mut self.buffers {
            let r = b.buffered(ended);
            out = Some(match out {
                None => r,
                Some(o) => ranges::intersect(&o, &r),
            });
        }
        ranges::to_secs(&out.unwrap_or_default(), MAX_RANGES)
    }

    /// The tracks of every source buffer (first configuration), with the
    /// container each came in.
    pub fn tracks(&self) -> Vec<(TrackInfo, Container)> {
        self.buffers
            .iter()
            .flat_map(|b| b.tracks.iter())
            .map(|t| ((*t.configs[0]).clone(), t.containers[0]))
            .collect()
    }

    /// The next frame of the `selected` tracks in decode order.
    pub fn next_packet(&mut self, selected: &[u64]) -> Next {
        let ended = self.ended;
        // (time, buffer, track, frame index or None: waiting)
        let mut best: Option<(i64, usize, usize, Option<usize>)> = None;
        for (bi, b) in self.buffers.iter().enumerate() {
            for (ti, t) in b.tracks.iter().enumerate() {
                if !selected.contains(&t.id) {
                    continue;
                }
                let (time, frame) = match t.peek(ended) {
                    Peek::End => continue,
                    Peek::Frame(i) => (t.frames[i].dts, Some(i)),
                    Peek::Wait => (t.read_time().unwrap_or(i64::MIN), None),
                };
                let better = match best {
                    None => true,
                    Some((bt, _, _, bf)) => {
                        time < bt || (time == bt && frame.is_some() && bf.is_none())
                    }
                };
                if better {
                    best = Some((time, bi, ti, frame));
                }
            }
        }
        match best {
            None => Next::End,
            Some((_, _, _, None)) => Next::Wait,
            Some((_, bi, ti, Some(i))) => Next::Packet(self.buffers[bi].tracks[ti].take(i)),
        }
    }

    /// Positions the `selected` tracks' readers for a seek to `target_us`:
    /// the video keyframe's time, or `None` while the target is not
    /// buffered in every track.
    pub fn seek(&mut self, selected: &[u64], target_us: i64) -> Option<i64> {
        let ended = self.ended;
        let mut video_key: Option<i64> = None;
        let mut audio_key: Option<i64> = None;
        for b in &mut self.buffers {
            for t in &mut b.tracks {
                if !selected.contains(&t.id) {
                    continue;
                }
                let at = match t.seek(target_us) {
                    Some(k) => k,
                    None => {
                        let past_end = t.highest_end().is_none_or(|h| target_us >= h);
                        if ended && past_end {
                            // Nothing left to play in this track.
                            t.read = buffer::ReadState {
                                last_dts: Some(i64::MAX),
                                ..buffer::ReadState::default()
                            };
                            target_us
                        } else {
                            return None;
                        }
                    }
                };
                let slot = if t.kind == TrackKind::Video {
                    &mut video_key
                } else {
                    &mut audio_key
                };
                *slot = Some(slot.map_or(at, |k: i64| k.min(at)));
            }
        }
        Some(video_key.or(audio_key).unwrap_or(target_us))
    }
}

/// A media source shared by the player's control thread (commands) and
/// its demux thread (reads).
#[derive(Debug, Default)]
pub struct MseShared {
    state: Mutex<MseState>,
    cv: Condvar,
}

/// [`MseShared`]'s state.
#[derive(Debug, Default)]
pub struct MseState {
    /// The media source.
    pub engine: MediaSourceEngine,
    /// Reads return `Interrupted` until [`MseShared::resume`].
    interrupted: bool,
    /// The load is over.
    closed: bool,
}

impl MseShared {
    /// A new, open media source.
    pub fn new() -> Arc<MseShared> {
        Arc::new(MseShared::default())
    }

    /// Locks the state.
    pub fn lock(&self) -> MutexGuard<'_, MseState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wakes the reader (the buffers changed).
    pub fn notify(&self) {
        self.cv.notify_all();
    }

    /// Makes blocked and later reads return `Interrupted` (a seek or the
    /// end of the load).
    pub fn interrupt(&self) {
        self.lock().interrupted = true;
        self.cv.notify_all();
    }

    /// Reads block again.
    pub fn resume(&self) {
        self.lock().interrupted = false;
    }

    /// The load is over: every read is interrupted for good.
    pub fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        st.interrupted = true;
        drop(st);
        self.cv.notify_all();
    }
}

/// How long a blocked read sleeps before looking again (a bound on missed
/// wake-ups).
const READ_POLL: Duration = Duration::from_millis(250);

/// The [`Demuxer`] over a media source (see the module documentation).
#[derive(Debug)]
pub struct MseDemuxer {
    shared: Arc<MseShared>,
    tracks: Vec<TrackInfo>,
    selected: Vec<u64>,
    duration: Option<i64>,
}

impl MseDemuxer {
    /// A demuxer of the media source's current tracks (all initialized).
    pub fn new(shared: Arc<MseShared>) -> MseDemuxer {
        let (tracks, duration) = {
            let st = shared.lock();
            let d = st.engine.duration();
            (
                st.engine
                    .tracks()
                    .into_iter()
                    .map(|(t, _)| t)
                    .collect::<Vec<_>>(),
                (d.is_finite() && d > 0.0).then(|| ranges::micros(d)),
            )
        };
        let selected = tracks.iter().map(|t| t.id).collect();
        MseDemuxer {
            shared,
            tracks,
            selected,
            duration,
        }
    }

    fn wait<'a>(&self, st: MutexGuard<'a, MseState>) -> MutexGuard<'a, MseState> {
        self.shared
            .cv
            .wait_timeout(st, READ_POLL)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

impl Demuxer for MseDemuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn duration_us(&self) -> Option<i64> {
        self.duration
    }

    fn next_packet(&mut self) -> Result<Option<Packet>, DemuxError> {
        let mut st = self.shared.lock();
        loop {
            if st.interrupted || st.closed {
                return Err(DemuxError::Interrupted);
            }
            match st.engine.next_packet(&self.selected) {
                Next::Packet(p) => return Ok(Some(p)),
                Next::End => return Ok(None),
                Next::Wait => st = self.wait(st),
            }
        }
    }

    fn select(&mut self, tracks: &[u64]) {
        self.selected = tracks.to_vec();
    }

    fn seek(&mut self, target_us: i64) -> Result<i64, DemuxError> {
        let mut st = self.shared.lock();
        loop {
            if st.interrupted || st.closed {
                return Err(DemuxError::Interrupted);
            }
            if let Some(k) = st.engine.seek(&self.selected, target_us) {
                return Ok(k);
            }
            st = self.wait(st);
        }
    }
}
