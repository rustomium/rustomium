//! The WebM byte stream format for MSE
//! (<https://w3c.github.io/mse-byte-stream-format-webm/>): an
//! initialization segment is an `EBML` header and a `Segment` (known or
//! unknown size) up to its `Tracks`; media segments are `Cluster`s (known or
//! unknown size). `SeekHead`, `Cues`, `Tags`, `Void`... are skipped without
//! being buffered; `Info`, `Tracks`, `Timestamp` and blocks are buffered
//! whole (bounded) and parsed with the file demuxer's slice parsers.
//!
//! Frames without a duration (a `SimpleBlock` in a track without
//! `DefaultDuration`, not Opus) are held back until the track's next frame
//! (the difference is the duration) or the end of the cluster (the last
//! duration seen).

use super::stream::{
    ByteStream, InitSegment, Pending, RawFrame, StreamEvent, opus_packet_duration,
};
use crate::demux::ebml::{self, Children, ID_CRC32, ID_EBML, ID_VOID};
use crate::demux::webm::*;
use crate::demux::{
    Container, DemuxError, MAX_HEADER_BYTES, MAX_PACKET_BYTES, TrackCodec, TrackKind, corrupt,
};

/// Largest `EBML` header element.
const MAX_EBML_HEADER: u64 = 4096;
/// Largest `Timestamp`.
const MAX_SMALL: u64 = 64;
/// Duration assumed for a held-back frame with nothing to go by (µs).
const FALLBACK_DURATION: i64 = 33_333;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Before a `Segment`.
    Top,
    /// Inside a `Segment`, between level-1 elements.
    Segment,
    /// Inside a `Cluster`.
    Cluster,
}

/// A track of the current initialization segment.
#[derive(Debug, Clone)]
struct Track {
    number: u64,
    audio: bool,
    opus: bool,
    default_us: Option<i64>,
    /// The last frame duration seen (for held-back frames).
    last_us: Option<i64>,
}

/// The WebM byte-stream parser.
#[derive(Debug)]
pub(crate) struct WebmStream {
    input: Pending,
    level: Level,
    /// Payload bytes of the current element still to skip.
    skip: u64,
    cluster_end: Option<u64>,
    /// The `Segment` header was seen and no `Tracks` yet.
    in_init: bool,
    timestamp_scale: u64,
    duration: Option<f64>,
    tracks: Vec<Track>,
    cluster_ts: Option<i64>,
    /// Frames waiting for their duration (one per track at most).
    held: Vec<RawFrame>,
}

impl WebmStream {
    pub(crate) fn new() -> WebmStream {
        WebmStream {
            input: Pending::default(),
            level: Level::Top,
            skip: 0,
            cluster_end: None,
            in_init: false,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            duration: None,
            tracks: Vec::new(),
            cluster_ts: None,
            held: Vec::new(),
        }
    }

    fn ticks_to_us(&self, ticks: i64) -> i64 {
        crate::demux::scale(ticks, self.timestamp_scale, 1000)
    }

    /// Ends the current cluster: held-back frames get the last duration.
    fn end_cluster(&mut self, out: &mut Vec<StreamEvent>) {
        self.level = Level::Segment;
        self.cluster_end = None;
        self.cluster_ts = None;
        self.flush_held(out);
    }

    fn flush_held(&mut self, out: &mut Vec<StreamEvent>) {
        for mut f in std::mem::take(&mut self.held) {
            let t = self.tracks.iter().find(|t| t.number == f.track);
            f.duration = t
                .and_then(|t| t.last_us.or(t.default_us))
                .unwrap_or(FALLBACK_DURATION)
                .max(1);
            out.push(StreamEvent::Frame(f));
        }
    }

    /// Emits a frame, or holds it back until its duration is known.
    fn emit(&mut self, mut frame: RawFrame, known: Option<i64>, out: &mut Vec<StreamEvent>) {
        let idx = self.tracks.iter().position(|t| t.number == frame.track);
        // The previous frame of the track learns its duration.
        if let Some(i) = self.held.iter().position(|h| h.track == frame.track) {
            let mut prev = self.held.remove(i);
            let d = frame.pts - prev.pts;
            prev.duration = if d > 0 {
                d
            } else {
                idx.and_then(|i| self.tracks[i].last_us)
                    .unwrap_or(FALLBACK_DURATION)
            };
            if let Some(i) = idx {
                self.tracks[i].last_us = Some(prev.duration);
            }
            out.push(StreamEvent::Frame(prev));
        }
        match known.filter(|&d| d > 0) {
            Some(d) => {
                frame.duration = d;
                if let Some(i) = idx {
                    self.tracks[i].last_us = Some(d);
                }
                out.push(StreamEvent::Frame(frame));
            }
            None => self.held.push(frame),
        }
    }

    /// A `SimpleBlock` (`group`: None) or `BlockGroup` payload.
    fn block(
        &mut self,
        data: &[u8],
        group: bool,
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), DemuxError> {
        let Some(cluster_ts) = self.cluster_ts else {
            return Err(corrupt("block before the cluster's timestamp"));
        };
        let (block_bytes, mut keyframe, duration_ticks, padding_ns) = if group {
            let (mut block, mut duration, mut reference, mut padding) = (None, None, false, 0);
            for child in Children::new(data) {
                let (id, d) = child?;
                match id {
                    ID_BLOCK => block = Some(d),
                    ID_BLOCK_DURATION => duration = Some(ebml::uint(d)?),
                    ID_REFERENCE_BLOCK => reference = true,
                    ID_DISCARD_PADDING => padding = ebml::int(d)?,
                    _ => {}
                }
            }
            let Some(block) = block else { return Ok(()) };
            (block, !reference, duration, padding)
        } else {
            (data, false, None, 0)
        };
        let block = parse_block(block_bytes)?;
        if !group {
            keyframe = block.keyframe();
        }
        let Some(track) = self
            .tracks
            .iter()
            .find(|t| t.number == block.track)
            .cloned()
        else {
            // A track the initialization segment did not list: ignored.
            return Ok(());
        };
        let base = self.ticks_to_us(cluster_ts.saturating_add(i64::from(block.timecode)));
        let block_us = duration_ticks
            .and_then(|d| i64::try_from(d).ok())
            .map(|d| self.ticks_to_us(d));
        let n = block.frames.len();
        for (i, range) in block.frames.iter().enumerate() {
            let bytes = block_bytes[range.clone()].to_vec();
            if bytes.len() > MAX_PACKET_BYTES {
                return Err(corrupt("frame too large"));
            }
            let pts = if n == 1 {
                base
            } else {
                base.saturating_add(track.default_us.unwrap_or(0).saturating_mul(i as i64))
            };
            let known = if track.opus {
                opus_packet_duration(&bytes)
            } else if n == 1 {
                block_us.or(track.default_us)
            } else {
                track.default_us
            };
            let frame = RawFrame {
                track: track.number,
                pts,
                dts: pts,
                duration: 0,
                // Audio frames are all random access points.
                keyframe: keyframe || track.audio,
                data: bytes,
                discard_padding: if i + 1 == n { padding_ns / 1000 } else { 0 },
            };
            self.emit(frame, known, out);
        }
        Ok(())
    }

    fn tracks_element(
        &mut self,
        data: &[u8],
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), DemuxError> {
        let tracks = parse_tracks(data)?;
        self.flush_held(out);
        self.tracks = tracks
            .iter()
            .map(|t| Track {
                number: t.info.id,
                audio: t.info.kind == TrackKind::Audio,
                opus: t.info.codec == TrackCodec::Opus,
                default_us: t
                    .default_duration_ns
                    .and_then(|d| i64::try_from(d / 1000).ok())
                    .filter(|&d| d > 0),
                last_us: None,
            })
            .collect();
        self.in_init = false;
        let duration_us = self.duration.map(|d| {
            let ns = d * self.timestamp_scale as f64;
            (ns / 1000.0).round() as i64
        });
        out.push(StreamEvent::Init(InitSegment {
            tracks: tracks.into_iter().map(|t| t.info).collect(),
            duration_us,
            container: Container::WebM,
        }));
        Ok(())
    }

    /// Parses what it can; `Ok(false)` when more bytes are needed.
    fn step(&mut self, out: &mut Vec<StreamEvent>) -> Result<bool, DemuxError> {
        if self.skip > 0 {
            let n = self.skip.min(self.input.len() as u64) as usize;
            self.input.consume(n);
            self.skip -= n as u64;
            if self.skip > 0 {
                return Ok(false);
            }
        }
        let offset = self.input.offset;
        if self.level == Level::Cluster && self.cluster_end.is_some_and(|e| offset >= e) {
            self.end_cluster(out);
            return Ok(true);
        }
        let Some(h) = ebml::element_header(self.input.data())? else {
            return Ok(false);
        };
        let start = offset;
        let payload_start = start + h.header_len as u64;
        // Whole-element reads (bounded) for the elements we parse.
        let whole = |max: u64, input: &Pending| -> Result<Option<usize>, DemuxError> {
            let size = h
                .size
                .ok_or_else(|| corrupt("unknown size where a size is needed"))?;
            if size > max {
                return Err(corrupt("element too large"));
            }
            let total = h.header_len + size as usize;
            Ok((input.len() >= total).then_some(total))
        };
        match self.level {
            Level::Top => match h.id {
                ID_EBML => {
                    let Some(total) = whole(MAX_EBML_HEADER, &self.input)? else {
                        return Ok(false);
                    };
                    ebml::parse_ebml_header(&self.input.data()[h.header_len..total])?;
                    self.input.consume(total);
                }
                ID_SEGMENT => {
                    // The Segment's size is not followed: media segments
                    // are appended in any order, repeated, or come from
                    // another file of the same stream (as in Chrome).
                    self.level = Level::Segment;
                    self.in_init = true;
                    self.timestamp_scale = DEFAULT_TIMESTAMP_SCALE;
                    self.duration = None;
                    self.input.consume(h.header_len);
                }
                ID_VOID | ID_CRC32 => self.skip_element(h)?,
                ID_CLUSTER if !self.tracks.is_empty() => self.level = Level::Segment,
                _ => return Err(corrupt("unexpected element before a Segment")),
            },
            Level::Segment => match h.id {
                ID_EBML => {
                    // A new initialization segment (the previous Segment
                    // had an unknown size).
                    self.level = Level::Top;
                }
                ID_SEGMENT => {
                    self.level = Level::Top;
                }
                ID_INFO => {
                    let Some(total) = whole(MAX_HEADER_BYTES, &self.input)? else {
                        return Ok(false);
                    };
                    let info = parse_info(&self.input.data()[h.header_len..total])?;
                    self.timestamp_scale = info.timestamp_scale;
                    self.duration = info.duration;
                    self.input.consume(total);
                }
                ID_TRACKS => {
                    let Some(total) = whole(MAX_HEADER_BYTES, &self.input)? else {
                        return Ok(false);
                    };
                    let data = self.input.data()[h.header_len..total].to_vec();
                    self.input.consume(total);
                    self.tracks_element(&data, out)?;
                }
                ID_CLUSTER => {
                    if self.tracks.is_empty() || self.in_init {
                        return Err(corrupt("media segment before an initialization segment"));
                    }
                    self.level = Level::Cluster;
                    self.cluster_end = h.size.and_then(|s| payload_start.checked_add(s));
                    self.cluster_ts = None;
                    self.input.consume(h.header_len);
                }
                _ => self.skip_element(h)?,
            },
            Level::Cluster => match h.id {
                ID_TIMESTAMP => {
                    let Some(total) = whole(MAX_SMALL, &self.input)? else {
                        return Ok(false);
                    };
                    let ts = ebml::uint(&self.input.data()[h.header_len..total])?;
                    self.cluster_ts =
                        Some(i64::try_from(ts).map_err(|_| corrupt("timestamp overflows"))?);
                    self.input.consume(total);
                }
                ID_SIMPLE_BLOCK | ID_BLOCK_GROUP => {
                    let Some(total) = whole(MAX_PACKET_BYTES as u64 + 4096, &self.input)? else {
                        return Ok(false);
                    };
                    let data = self.input.data()[h.header_len..total].to_vec();
                    self.input.consume(total);
                    self.block(&data, h.id == ID_BLOCK_GROUP, out)?;
                }
                ID_CLUSTER | ID_EBML | ID_SEGMENT | ID_INFO | ID_TRACKS | ID_CUES
                | ID_SEEK_HEAD | ID_TAGS | ID_CHAPTERS | ID_ATTACHMENTS => {
                    // The end of an unknown-size (or overrunning) cluster.
                    self.end_cluster(out);
                }
                _ => self.skip_element(h)?,
            },
        }
        Ok(true)
    }

    fn skip_element(&mut self, h: ebml::ElementHeader) -> Result<(), DemuxError> {
        let size = h
            .size
            .ok_or_else(|| corrupt("unknown-size element that cannot be skipped"))?;
        self.input.consume(h.header_len);
        self.skip = size;
        Ok(())
    }
}

impl ByteStream for WebmStream {
    fn push(&mut self, data: &[u8], out: &mut Vec<StreamEvent>) -> Result<(), DemuxError> {
        self.input.push(data)?;
        // Each step consumes bytes or changes level; bounded by the input.
        let mut guard = 0usize;
        while self.step(out)? {
            guard += 1;
            if guard > 1 << 26 {
                return Err(corrupt("parser made no progress"));
            }
        }
        Ok(())
    }

    fn reset(&mut self, out: &mut Vec<StreamEvent>) {
        self.flush_held(out);
        self.input.clear();
        self.skip = 0;
        // A new segment must start with an initialization segment or a
        // Cluster at the segment level.
        if self.level == Level::Cluster {
            self.level = Level::Segment;
        }
        self.cluster_end = None;
        self.cluster_ts = None;
    }

    fn in_media_segment(&self) -> bool {
        self.level == Level::Cluster
    }
}
