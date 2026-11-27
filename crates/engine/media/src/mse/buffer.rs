//! A `SourceBuffer` in the media process: the byte-stream parser, the
//! spec's coded frame processing
//! (<https://w3c.github.io/media-source/#sourcebuffer-coded-frame-processing>),
//! the track buffers, coded frame removal and eviction, and the read
//! cursors the player's demux thread uses.
//!
//! Timestamps are µs. Track buffers hold coded frames in decode order;
//! `buffered` is computed from their presentation intervals (adjacent
//! frames closer than one frame duration merge). Frames are inserted with a
//! binary search on the decode timestamp; overlap removal and dependency
//! removal (up to the next random access point) scan only the frames near
//! the new one.

use std::sync::Arc;

use super::ranges::{self, Ranges, secs};
use super::stream::{ByteStream, InitSegment, RawFrame, StreamEvent, parser_for};
use crate::demux::{Container, Packet, TrackInfo, TrackKind};
use crate::protocol::AppendMode;

/// Presentation and decode timestamps of one frame are at most this far
/// apart (µs): bounds the scans of overlap removal.
const MAX_REORDER: i64 = 10_000_000;
/// A seek target may be this far before a range's start and still use
/// the range (µs): media rarely starts exactly at 0.
pub(crate) const START_SLACK: i64 = 250_000;
/// A reader continues over gaps up to this long (µs), or two frame
/// durations if longer.
const GAP_SLACK: i64 = 100_000;
/// Eviction keeps this much (µs) ahead of the playback position.
const KEEP_AHEAD: i64 = 10_000_000;
/// Most configurations (initialization segments that changed a track)
/// kept per track; frames of older ones decode with the oldest kept.
const MAX_CONFIGS: usize = 64;

/// Quota of a source buffer with video (bytes), as in Chrome.
pub const VIDEO_QUOTA: usize = 150 << 20;
/// Quota of an audio-only source buffer (bytes), as in Chrome.
pub const AUDIO_QUOTA: usize = 12 << 20;

/// A buffered coded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
    pub discard_padding: i64,
    /// Index into [`TrackBuffer::configs`].
    pub config: usize,
}

impl Frame {
    pub(crate) fn end(&self) -> i64 {
        self.pts.saturating_add(self.duration)
    }
}

/// Where a track's reader is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReadState {
    /// Decode timestamp of the last frame read.
    pub last_dts: Option<i64>,
    /// Presentation end of the last frame read.
    pub last_end: Option<i64>,
    pub last_duration: i64,
    /// After a seek: the next frame is the first with a decode timestamp
    /// at or after this.
    pub start_dts: Option<i64>,
    /// Frames the reader was about to read were removed: continue at the
    /// next random access point.
    pub need_key: bool,
    /// The configuration of the last frame read.
    pub config: Option<usize>,
}

/// What a reader finds next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Peek {
    /// The frame at this index.
    Frame(usize),
    /// Nothing contiguous yet.
    Wait,
    /// Nothing more (the media source ended).
    End,
}

/// One track's coded frames.
#[derive(Debug)]
pub(crate) struct TrackBuffer {
    /// The id packets carry (unique in the media source).
    pub id: u64,
    pub kind: TrackKind,
    /// Its configurations (each initialization segment that changed it).
    pub configs: Vec<Arc<TrackInfo>>,
    /// The containers the configurations came in.
    pub containers: Vec<Container>,
    /// Frames in decode order.
    pub frames: Vec<Frame>,
    pub bytes: usize,
    last_dts: Option<i64>,
    last_duration: Option<i64>,
    highest_end: Option<i64>,
    need_rap: bool,
    pub read: ReadState,
    ranges: Option<Ranges>,
}

impl TrackBuffer {
    fn new(id: u64, info: &TrackInfo, container: Container) -> TrackBuffer {
        let mut info = info.clone();
        info.id = id;
        TrackBuffer {
            id,
            kind: info.kind,
            configs: vec![Arc::new(info)],
            containers: vec![container],
            frames: Vec::new(),
            bytes: 0,
            last_dts: None,
            last_duration: None,
            highest_end: None,
            need_rap: true,
            read: ReadState::default(),
            ranges: None,
        }
    }

    /// The configuration frames appended now get.
    fn config(&self) -> usize {
        self.configs.len() - 1
    }

    /// A new initialization segment for this track.
    fn update_config(&mut self, info: &TrackInfo, container: Container) {
        let mut info = info.clone();
        info.id = self.id;
        if *self.configs[self.config()] == info && self.containers[self.config()] == container {
            return;
        }
        if self.configs.len() >= MAX_CONFIGS {
            // Frames refer to configurations by index: keep the indices.
            let last = self.config();
            self.configs[last] = Arc::new(info);
            self.containers[last] = container;
            return;
        }
        self.configs.push(Arc::new(info));
        self.containers.push(container);
    }

    /// The presentation ranges (cached).
    pub(crate) fn ranges(&mut self) -> &Ranges {
        if self.ranges.is_none() {
            let items = self
                .frames
                .iter()
                .map(|f| (f.pts, f.end(), f.duration.max(1_000)))
                .collect();
            self.ranges = Some(ranges::from_intervals(items));
        }
        self.ranges.get_or_insert_with(Vec::new)
    }

    fn changed(&mut self) {
        self.ranges = None;
    }

    /// Whether frame `f` is one the reader has not read yet.
    fn ahead_of_reader(&self, f: &Frame) -> bool {
        match (self.read.start_dts, self.read.last_dts) {
            (Some(s), _) => f.dts >= s,
            (None, Some(l)) => f.dts > l,
            (None, None) => true,
        }
    }

    /// Removes the frames from index `lo` on that `remove` selects, and
    /// the frames depending on them (up to the next random access point in
    /// decode order). Frames with a decode timestamp past `hi_dts` are not
    /// tested (only removed as dependencies). Returns the bytes freed.
    fn remove_frames(&mut self, lo: usize, hi_dts: i64, remove: impl Fn(&Frame) -> bool) -> usize {
        let n = self.frames.len();
        let (mut w, mut r) = (lo, lo);
        let mut dropping = false;
        let mut freed = 0;
        let mut reader_hit = false;
        while r < n {
            let f = &self.frames[r];
            if !dropping && f.dts > hi_dts {
                break;
            }
            if remove(f) || (dropping && !f.keyframe) {
                dropping = true;
                freed += f.data.len();
                reader_hit |= self.ahead_of_reader(f);
            } else {
                dropping = false;
                self.frames.swap(w, r);
                w += 1;
            }
            r += 1;
        }
        if r > w {
            self.frames.drain(w..r);
            self.bytes -= freed;
            self.changed();
            if reader_hit && self.read.start_dts.is_none() {
                self.read.need_key = true;
            }
        }
        freed
    }

    /// Index of the first frame with a decode timestamp at or after `dts`.
    fn index_at(&self, dts: i64) -> usize {
        self.frames.partition_point(|f| f.dts < dts)
    }

    fn insert(&mut self, frame: Frame) {
        let at = self.frames.partition_point(|f| f.dts <= frame.dts);
        self.bytes += frame.data.len();
        self.frames.insert(at, frame);
        self.changed();
    }

    /// The highest presentation end buffered.
    pub(crate) fn highest_end(&mut self) -> Option<i64> {
        self.ranges().last().map(|r| r.1)
    }

    // ------------------------------------------------------------ reading

    fn next_index(&self) -> usize {
        match (self.read.start_dts, self.read.last_dts) {
            (Some(s), _) => self.index_at(s),
            (None, Some(l)) => self.frames.partition_point(|f| f.dts <= l),
            (None, None) => 0,
        }
    }

    /// What the reader finds next (`ended`: the media source ended).
    pub(crate) fn peek(&self, ended: bool) -> Peek {
        let mut i = self.next_index();
        if self.read.need_key {
            while i < self.frames.len() && !self.frames[i].keyframe {
                i += 1;
            }
        }
        let Some(f) = self.frames.get(i) else {
            return if ended { Peek::End } else { Peek::Wait };
        };
        // A gap in decode order: decode times are monotonic, presentation
        // times are not (H.264/HEVC B-frames: the next frame in decode
        // order may be presented several frame durations after the last
        // one read, which is no gap).
        if let Some(last_dts) = self.read.last_dts
            && !ended
        {
            let slack = (2 * self.read.last_duration).max(GAP_SLACK);
            let end = last_dts.saturating_add(self.read.last_duration);
            if f.dts > end.saturating_add(slack) {
                return Peek::Wait;
            }
        }
        Peek::Frame(i)
    }

    /// Reads frame `i` (from [`TrackBuffer::peek`]) as a packet.
    pub(crate) fn take(&mut self, i: usize) -> Packet {
        let f = &self.frames[i];
        let config = (self.read.config != Some(f.config) && self.read.config.is_some())
            .then(|| self.configs[f.config.min(self.configs.len() - 1)].clone());
        let packet = Packet {
            track: self.id,
            pts_us: f.pts,
            duration_us: u32::try_from(f.duration).ok(),
            keyframe: f.keyframe,
            data: f.data.clone(),
            discard_padding_us: f.discard_padding,
            config,
        };
        self.read = ReadState {
            last_dts: Some(f.dts),
            last_end: Some(f.end()),
            last_duration: f.duration,
            start_dts: None,
            need_key: false,
            config: Some(f.config),
        };
        packet
    }

    /// The time the reader is at (for interleaving tracks): the end of the
    /// last frame read, or the next frame's start.
    pub(crate) fn read_time(&self) -> Option<i64> {
        if let Some(e) = self.read.last_end {
            return Some(e);
        }
        self.frames.get(self.next_index()).map(|f| f.pts)
    }

    /// Positions the reader for a seek to `target`: at the last random
    /// access point at or before it in the buffered range holding it.
    /// `None` if `target` is not buffered.
    pub(crate) fn seek(&mut self, target: i64) -> Option<i64> {
        let range = ranges::containing(self.ranges(), target, START_SLACK)?;
        let t = target.max(range.0);
        let in_range = |f: &Frame| f.keyframe && f.pts >= range.0 && f.pts < range.1;
        let mut best: Option<usize> = None;
        for (i, f) in self.frames.iter().enumerate() {
            if in_range(f) && f.pts <= t && best.is_none_or(|b| self.frames[b].pts <= f.pts) {
                best = Some(i);
            }
        }
        let i = best.or_else(|| self.frames.iter().position(in_range))?;
        let f = &self.frames[i];
        let config = self.read.config;
        self.read = ReadState {
            start_dts: Some(f.dts),
            last_duration: f.duration,
            config,
            ..ReadState::default()
        };
        Some(f.pts)
    }
}

/// Media-source state a source buffer's operations update.
#[derive(Debug)]
pub(crate) struct Context<'a> {
    /// `MediaSource.duration` (NaN: not set yet).
    pub duration: &'a mut f64,
    /// The next track id.
    pub next_track: &'a mut u64,
}

/// The container of an MSE MIME type (`video/webm`, `audio/mp4`, ...).
pub(crate) fn container_of(mime: &str) -> Option<Container> {
    let essence = mime.split(';').next()?.trim().to_ascii_lowercase();
    match essence.as_str() {
        "video/webm" | "audio/webm" => Some(Container::WebM),
        "video/mp4" | "audio/mp4" => Some(Container::Mp4),
        _ => None,
    }
}

/// One source buffer.
pub(crate) struct SourceBuffer {
    pub id: u32,
    container: Container,
    parser: Box<dyn ByteStream>,
    pub mode: AppendMode,
    /// Seconds.
    pub timestamp_offset: f64,
    group_start: Option<i64>,
    group_end: i64,
    /// The append window, µs (`i64::MAX`: +∞).
    pub window: (i64, i64),
    pub initialized: bool,
    pub tracks: Vec<TrackBuffer>,
    /// Container track number → index in `tracks`, for the current
    /// initialization segment.
    map: Vec<(u64, usize)>,
    pub quota: usize,
}

impl std::fmt::Debug for SourceBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceBuffer")
            .field("id", &self.id)
            .field("container", &self.container)
            .field("tracks", &self.tracks.len())
            .finish_non_exhaustive()
    }
}

impl SourceBuffer {
    /// A source buffer for `mime` (`None`: not an MSE byte stream format).
    pub(crate) fn new(id: u32, mime: &str) -> Option<SourceBuffer> {
        let container = container_of(mime)?;
        let audio_only = mime.trim_start().to_ascii_lowercase().starts_with("audio/");
        Some(SourceBuffer {
            id,
            container,
            parser: parser_for(container),
            mode: AppendMode::Segments,
            timestamp_offset: 0.0,
            group_start: None,
            group_end: 0,
            window: (0, i64::MAX),
            initialized: false,
            tracks: Vec::new(),
            map: Vec::new(),
            quota: if audio_only { AUDIO_QUOTA } else { VIDEO_QUOTA },
        })
    }

    /// Bytes of media buffered.
    pub(crate) fn bytes(&self) -> usize {
        self.tracks.iter().map(|t| t.bytes).sum()
    }

    /// The `mode` setter's effect.
    pub(crate) fn set_mode(&mut self, mode: AppendMode) {
        if mode == AppendMode::Sequence {
            self.group_start = Some(self.group_end);
        }
        self.mode = mode;
    }

    /// The `timestampOffset` setter's effect.
    pub(crate) fn set_timestamp_offset(&mut self, offset: f64) {
        self.timestamp_offset = offset;
        if self.mode == AppendMode::Sequence {
            self.group_start = Some(ranges::micros(offset));
        }
    }

    /// `changeType()`: a new parser for the type; the next segment must be
    /// an initialization segment.
    pub(crate) fn change_type(&mut self, mime: &str, cx: &mut Context<'_>) {
        if let Some(container) = container_of(mime) {
            self.reset_parser(cx);
            self.container = container;
            self.parser = parser_for(container);
        }
    }

    /// MSE's "reset parser state" (`abort()`, `changeType()`, errors).
    pub(crate) fn reset_parser(&mut self, cx: &mut Context<'_>) {
        let mut events = Vec::new();
        if self.parser.in_media_segment() {
            self.parser.reset(&mut events);
            let _ = self.process(events, cx);
        } else {
            self.parser.reset(&mut events);
        }
        for t in &mut self.tracks {
            t.last_dts = None;
            t.last_duration = None;
            t.highest_end = None;
            t.need_rap = true;
        }
    }

    /// Runs appended bytes through the parser and coded frame processing.
    /// An error is MSE's append error (the parser is reset).
    pub(crate) fn append(&mut self, data: &[u8], cx: &mut Context<'_>) -> Result<(), String> {
        let mut events = Vec::new();
        let parsed = self.parser.push(data, &mut events);
        let processed = self.process(events, cx);
        let result = parsed.map_err(|e| e.to_string()).and(processed);
        if result.is_err() {
            self.reset_parser(cx);
        }
        result
    }

    fn process(&mut self, events: Vec<StreamEvent>, cx: &mut Context<'_>) -> Result<(), String> {
        for e in events {
            match e {
                StreamEvent::Init(init) => self.init_segment(init, cx)?,
                StreamEvent::Frame(f) => {
                    if !self.initialized {
                        return Err("media segment before an initialization segment".into());
                    }
                    self.coded_frame(f);
                }
            }
        }
        // Data past the duration extends it.
        let end = secs(self.group_end);
        if !cx.duration.is_nan() && end > *cx.duration {
            *cx.duration = end;
        }
        Ok(())
    }

    /// The initialization segment received algorithm.
    fn init_segment(&mut self, init: InitSegment, cx: &mut Context<'_>) -> Result<(), String> {
        if cx.duration.is_nan() {
            *cx.duration = init.duration_us.map_or(f64::INFINITY, |d| secs(d).max(0.0));
        }
        let av: Vec<&TrackInfo> = init
            .tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Audio | TrackKind::Video))
            .collect();
        if av.is_empty() {
            return Err("the initialization segment has no audio or video track".into());
        }
        if let Some(t) = av.iter().find(|t| !t.codec.supported()) {
            return Err(format!("unsupported codec {:?}", t.codec));
        }
        let mut map = Vec::new();
        if self.initialized {
            for kind in [TrackKind::Video, TrackKind::Audio] {
                let old: Vec<usize> = (0..self.tracks.len())
                    .filter(|&i| self.tracks[i].kind == kind)
                    .collect();
                let new: Vec<&&TrackInfo> = av.iter().filter(|t| t.kind == kind).collect();
                if old.len() != new.len() {
                    return Err(
                        "the initialization segment's tracks differ from the first one's".into(),
                    );
                }
                for (i, t) in old.into_iter().zip(new) {
                    self.tracks[i].update_config(t, init.container);
                    map.push((t.id, i));
                }
            }
        } else {
            for t in &av {
                *cx.next_track += 1;
                map.push((t.id, self.tracks.len()));
                self.tracks
                    .push(TrackBuffer::new(*cx.next_track, t, init.container));
            }
            if self.tracks.iter().all(|t| t.kind == TrackKind::Audio) {
                self.quota = AUDIO_QUOTA;
            }
            self.initialized = true;
        }
        self.map = map;
        Ok(())
    }

    /// The coded frame processing algorithm for one frame.
    fn coded_frame(&mut self, f: RawFrame) {
        let Some(&(_, ti)) = self.map.iter().find(|(n, _)| *n == f.track) else {
            return;
        };
        let duration = f.duration.max(1);
        let mut rounds = 0;
        loop {
            rounds += 1;
            if self.mode == AppendMode::Sequence
                && let Some(start) = self.group_start.take()
            {
                self.timestamp_offset = secs(start.saturating_sub(f.pts));
                self.group_end = start;
                for t in &mut self.tracks {
                    t.need_rap = true;
                }
            }
            let offset = ranges::micros(self.timestamp_offset);
            let pts = f.pts.saturating_add(offset);
            let dts = f.dts.saturating_add(offset);
            let t = &self.tracks[ti];
            let discontinuity = t
                .last_dts
                .is_some_and(|last| dts < last || dts - last > 2 * t.last_duration.unwrap_or(0));
            if discontinuity && rounds < 3 {
                match self.mode {
                    AppendMode::Segments => self.group_end = pts,
                    AppendMode::Sequence => self.group_start = Some(self.group_end),
                }
                for t in &mut self.tracks {
                    t.last_dts = None;
                    t.last_duration = None;
                    t.highest_end = None;
                    t.need_rap = true;
                }
                continue;
            }
            let end = pts.saturating_add(duration);
            let window = self.window;
            let t = &mut self.tracks[ti];
            if pts < window.0 || end > window.1 {
                t.need_rap = true;
                return;
            }
            if t.need_rap {
                if !f.keyframe {
                    return;
                }
                t.need_rap = false;
            }
            // Overlapping frames already buffered are replaced.
            let from = match t.highest_end {
                None => Some(pts),
                Some(h) if h <= pts => Some(h),
                Some(_) => None,
            };
            if let Some(from) = from {
                let lo = t.index_at(from.saturating_sub(MAX_REORDER));
                t.remove_frames(lo, end.saturating_add(MAX_REORDER), |o| {
                    o.pts >= from && o.pts < end
                });
            }
            let config = t.config();
            t.insert(Frame {
                pts,
                dts,
                duration,
                keyframe: f.keyframe,
                data: f.data,
                discard_padding: f.discard_padding,
                config,
            });
            t.last_dts = Some(dts);
            t.last_duration = Some(duration);
            t.highest_end = Some(t.highest_end.map_or(end, |h| h.max(end)));
            if end > self.group_end {
                self.group_end = end;
            }
            return;
        }
    }

    /// The range removal algorithm for `[start, end)` (µs).
    pub(crate) fn remove(&mut self, start: i64, end: i64) {
        for t in &mut self.tracks {
            // Up to the next random access point at or after the end.
            let remove_end = t
                .frames
                .iter()
                .filter(|f| f.keyframe && f.pts >= end)
                .map(|f| f.pts)
                .min()
                .unwrap_or(i64::MAX);
            t.remove_frames(0, i64::MAX, |f| f.pts >= start && f.pts < remove_end);
        }
    }

    /// The random access point at or before `current` in each track:
    /// eviction keeps it and everything after it.
    fn cut(t: &TrackBuffer, current: i64) -> usize {
        let mut cut = None;
        for (i, f) in t.frames.iter().enumerate() {
            if f.keyframe && f.pts <= current {
                cut = Some(i);
            }
        }
        cut.unwrap_or(0)
    }

    /// Bytes eviction could remove at playback position `current`.
    pub(crate) fn evictable(&self, current: i64) -> usize {
        let mut n = 0;
        for t in &self.tracks {
            let cut = Self::cut(t, current);
            n += t.frames[..cut].iter().map(|f| f.data.len()).sum::<usize>();
            let ahead = current.saturating_add(KEEP_AHEAD);
            n += t.frames[cut..]
                .iter()
                .filter(|f| f.pts > ahead)
                .map(|f| f.data.len())
                .sum::<usize>();
        }
        n
    }

    /// The coded frame eviction algorithm before appending `incoming`
    /// bytes at playback position `current`: groups of pictures before the
    /// position first (oldest first), then from the far end. Returns
    /// whether the buffer is still full.
    pub(crate) fn evict(&mut self, current: i64, incoming: usize) -> bool {
        let over = |sb: &SourceBuffer| (sb.bytes() + incoming).saturating_sub(sb.quota);
        // Before the position, one group of pictures at a time.
        while over(self) > 0 {
            let pick = self
                .tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| Self::cut(t, current) > 0)
                .min_by_key(|(_, t)| t.frames[0].dts)
                .map(|(i, _)| i);
            let Some(i) = pick else { break };
            let t = &mut self.tracks[i];
            let cut = Self::cut(t, current);
            // The first group: up to the next keyframe.
            let next = t.frames[1..cut]
                .iter()
                .position(|f| f.keyframe)
                .map_or(cut, |p| p + 1);
            let last_dts = t.frames[next - 1].dts;
            let first_dts = t.frames[0].dts;
            t.remove_frames(0, last_dts, |f| f.dts >= first_dts && f.dts <= last_dts);
        }
        // From the end, beyond what plays soon.
        let ahead = current.saturating_add(KEEP_AHEAD);
        while over(self) > 0 {
            let pick = self
                .tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.frames.last().is_some_and(|f| f.pts > ahead))
                .max_by_key(|(_, t)| t.frames.last().map_or(0, |f| f.pts))
                .map(|(i, _)| i);
            let Some(i) = pick else { break };
            let t = &mut self.tracks[i];
            // The last group, but nothing at or before `ahead`.
            let key = t
                .frames
                .iter()
                .rposition(|f| f.keyframe && f.pts > ahead)
                .unwrap_or(t.frames.len() - 1);
            let before = t.frames.len();
            t.remove_frames(key, i64::MAX, |f| f.pts > ahead);
            if t.frames.len() == before {
                break;
            }
        }
        over(self) > 0
    }

    /// `buffered`: the intersection of the track buffers' ranges (µs);
    /// `ended`: the last range of each track extends to the highest end.
    pub(crate) fn buffered(&mut self, ended: bool) -> Ranges {
        let highest = self.highest_end();
        let mut out: Option<Ranges> = None;
        for t in &mut self.tracks {
            let mut r = t.ranges().clone();
            if ended && let (Some(last), Some(h)) = (r.last_mut(), highest) {
                last.1 = last.1.max(h);
            }
            out = Some(match out {
                None => r,
                Some(o) => ranges::intersect(&o, &r),
            });
        }
        out.unwrap_or_default()
    }

    /// The highest presentation end buffered in any track.
    pub(crate) fn highest_end(&mut self) -> Option<i64> {
        self.tracks
            .iter_mut()
            .filter_map(TrackBuffer::highest_end)
            .max()
    }
}
