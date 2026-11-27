//! WebM/Matroska: slice parsers for the Segment's header elements and
//! Blocks (with Xiph, fixed and EBML lacing), and [`WebmDemuxer`], the
//! file driver over a [`ReadSeek`].
//!
//! The driver reads the EBML header, then the Segment's level-1 elements up
//! to the first Cluster (SeekHead, Info, Tracks, Cues; others skipped by
//! size), then follows the SeekHead for whatever comes after the Clusters
//! (usually Cues at the end: one range request). Packets are read one
//! element at a time; the cursor (byte offset and the enclosing Cluster's
//! state) only moves once an element was fully read, so an interrupted read
//! is simply retried. Unknown-size Segments and Clusters (live streams) end
//! where the next Cluster or level-1 element begins.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;

use super::ebml::{self, Children, ElementHeader, ID_EBML};
use super::{
    DemuxError, Demuxer, Input, MAX_CUES, MAX_HEADER_BYTES, MAX_PACKET_BYTES, MAX_TRACKS, Packet,
    ReadSeek, TrackCodec, TrackInfo, TrackKind, VideoCodec, cicp_color, corrupt, header_io_error,
    scale, stream_io_error,
};

/// `Segment`.
pub const ID_SEGMENT: u32 = 0x1853_8067;
/// `SeekHead`.
pub const ID_SEEK_HEAD: u32 = 0x114D_9B74;
/// `Seek` (in `SeekHead`).
pub const ID_SEEK: u32 = 0x4DBB;
/// `SeekID`.
pub const ID_SEEK_ID: u32 = 0x53AB;
/// `SeekPosition`.
pub const ID_SEEK_POSITION: u32 = 0x53AC;
/// `Info`.
pub const ID_INFO: u32 = 0x1549_A966;
/// `TimestampScale` (ns per tick).
pub const ID_TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
/// `Duration` (float, ticks).
pub const ID_DURATION: u32 = 0x4489;
/// `Tracks`.
pub const ID_TRACKS: u32 = 0x1654_AE6B;
/// `TrackEntry`.
pub const ID_TRACK_ENTRY: u32 = 0xAE;
/// `TrackNumber`.
pub const ID_TRACK_NUMBER: u32 = 0xD7;
/// `TrackType` (1 video, 2 audio).
pub const ID_TRACK_TYPE: u32 = 0x83;
/// `FlagEnabled`.
pub const ID_FLAG_ENABLED: u32 = 0xB9;
/// `FlagDefault`.
pub const ID_FLAG_DEFAULT: u32 = 0x88;
/// `CodecID`.
pub const ID_CODEC_ID: u32 = 0x86;
/// `CodecPrivate`.
pub const ID_CODEC_PRIVATE: u32 = 0x63A2;
/// `CodecDelay` (ns).
pub const ID_CODEC_DELAY: u32 = 0x56AA;
/// `SeekPreRoll` (ns).
pub const ID_SEEK_PRE_ROLL: u32 = 0x56BB;
/// `DefaultDuration` (ns per frame).
pub const ID_DEFAULT_DURATION: u32 = 0x23_E383;
/// `Video`.
pub const ID_VIDEO: u32 = 0xE0;
/// `PixelWidth`.
pub const ID_PIXEL_WIDTH: u32 = 0xB0;
/// `PixelHeight`.
pub const ID_PIXEL_HEIGHT: u32 = 0xBA;
/// `DisplayWidth`.
pub const ID_DISPLAY_WIDTH: u32 = 0x54B0;
/// `DisplayHeight`.
pub const ID_DISPLAY_HEIGHT: u32 = 0x54BA;
/// `DisplayUnit` (0 pixels; otherwise the display size is an aspect ratio).
pub const ID_DISPLAY_UNIT: u32 = 0x54B2;
/// `Colour`.
pub const ID_COLOUR: u32 = 0x55B0;
/// `MatrixCoefficients`.
pub const ID_MATRIX: u32 = 0x55B1;
/// `Range` (1 broadcast, 2 full).
pub const ID_RANGE: u32 = 0x55B9;
/// `TransferCharacteristics`.
pub const ID_TRANSFER: u32 = 0x55BA;
/// `Primaries`.
pub const ID_PRIMARIES: u32 = 0x55BB;
/// `Audio`.
pub const ID_AUDIO: u32 = 0xE1;
/// `SamplingFrequency` (float).
pub const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
/// `Channels`.
pub const ID_CHANNELS: u32 = 0x9F;
/// `ContentEncodings` (compression or encryption).
pub const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
/// `Cluster`.
pub const ID_CLUSTER: u32 = 0x1F43_B675;
/// `Timestamp` (of a Cluster).
pub const ID_TIMESTAMP: u32 = 0xE7;
/// `SimpleBlock`.
pub const ID_SIMPLE_BLOCK: u32 = 0xA3;
/// `BlockGroup`.
pub const ID_BLOCK_GROUP: u32 = 0xA0;
/// `Block` (in `BlockGroup`).
pub const ID_BLOCK: u32 = 0xA1;
/// `BlockDuration` (ticks).
pub const ID_BLOCK_DURATION: u32 = 0x9B;
/// `ReferenceBlock` (present ⇒ not a keyframe).
pub const ID_REFERENCE_BLOCK: u32 = 0xFB;
/// `DiscardPadding` (signed ns).
pub const ID_DISCARD_PADDING: u32 = 0x75A2;
/// `Cues`.
pub const ID_CUES: u32 = 0x1C53_BB6B;
/// `CuePoint`.
pub const ID_CUE_POINT: u32 = 0xBB;
/// `CueTime` (ticks).
pub const ID_CUE_TIME: u32 = 0xB3;
/// `CueTrackPositions`.
pub const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
/// `CueTrack`.
pub const ID_CUE_TRACK: u32 = 0xF7;
/// `CueClusterPosition` (relative to the Segment's data).
pub const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
/// `Tags`.
pub const ID_TAGS: u32 = 0x1254_C367;
/// `Chapters`.
pub const ID_CHAPTERS: u32 = 0x1043_A770;
/// `Attachments`.
pub const ID_ATTACHMENTS: u32 = 0x1941_A469;

/// Default `TimestampScale`: 1 ms ticks.
pub const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

/// Level-1 (Segment child) IDs other than Cluster: they end an
/// unknown-size Cluster.
fn is_level1(id: u32) -> bool {
    matches!(
        id,
        ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CUES | ID_TAGS | ID_CHAPTERS | ID_ATTACHMENTS
    )
}

// ---------------------------------------------------------------------------
// Slice parsers.

/// The `Info` element's fields we use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SegmentInfo {
    /// Nanoseconds per tick.
    pub timestamp_scale: u64,
    /// Duration in ticks, if given.
    pub duration: Option<f64>,
}

/// Parses `Info` data.
pub fn parse_info(data: &[u8]) -> Result<SegmentInfo, DemuxError> {
    let mut info = SegmentInfo {
        timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
        duration: None,
    };
    for child in Children::new(data) {
        let (id, d) = child?;
        match id {
            ID_TIMESTAMP_SCALE => match ebml::uint(d)? {
                0 => return Err(corrupt("zero TimestampScale")),
                s => info.timestamp_scale = s,
            },
            ID_DURATION => {
                let v = ebml::float(d)?;
                info.duration = (v.is_finite() && v >= 0.0).then_some(v);
            }
            _ => {}
        }
    }
    Ok(info)
}

/// A WebM track: the common description plus what the driver needs.
#[derive(Debug, Clone, PartialEq)]
pub struct WebmTrack {
    /// The track.
    pub info: TrackInfo,
    /// `DefaultDuration` (ns per frame), if given.
    pub default_duration_ns: Option<u64>,
}

fn codec_from_id(codec_id: &str) -> TrackCodec {
    match codec_id {
        "V_VP8" => TrackCodec::Video(VideoCodec::Vp8),
        "V_VP9" => TrackCodec::Video(VideoCodec::Vp9),
        "V_AV1" => TrackCodec::Video(VideoCodec::Av1),
        // CodecPrivate is the avcC / hvcC record (Matroska codec mappings).
        "V_MPEG4/ISO/AVC" => TrackCodec::Video(VideoCodec::H264),
        "V_MPEGH/ISO/HEVC" => TrackCodec::Video(VideoCodec::Hevc),
        "A_OPUS" => TrackCodec::Opus,
        "A_VORBIS" => TrackCodec::Vorbis,
        // CodecPrivate is the AudioSpecificConfig (the older
        // `A_AAC/MPEG4/LC`-style ids without one are not supported).
        "A_AAC" => TrackCodec::Aac,
        other => TrackCodec::Unsupported(other.to_owned()),
    }
}

/// A `u32` from an element value (0 if it does not fit).
fn u32_of(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(0)
}

/// Nanoseconds to µs, saturated.
fn ns_to_us(ns: u64) -> i64 {
    i64::try_from(ns / 1000).unwrap_or(i64::MAX)
}

fn parse_video(data: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    let (mut dw, mut dh, mut unit) = (0u64, 0u64, 0u64);
    for child in Children::new(data) {
        let (id, d) = child?;
        match id {
            ID_PIXEL_WIDTH => t.width = u32_of(ebml::uint(d)?),
            ID_PIXEL_HEIGHT => t.height = u32_of(ebml::uint(d)?),
            ID_DISPLAY_WIDTH => dw = ebml::uint(d)?,
            ID_DISPLAY_HEIGHT => dh = ebml::uint(d)?,
            ID_DISPLAY_UNIT => unit = ebml::uint(d)?,
            ID_COLOUR => {
                let (mut matrix, mut range, mut transfer, mut primaries) = (2, 0, 2, 2);
                for c in Children::new(d) {
                    let (id, v) = c?;
                    match id {
                        ID_MATRIX => matrix = ebml::uint(v)?,
                        ID_RANGE => range = ebml::uint(v)?,
                        ID_TRANSFER => transfer = ebml::uint(v)?,
                        ID_PRIMARIES => primaries = ebml::uint(v)?,
                        _ => {}
                    }
                }
                t.color = cicp_color(primaries, transfer, matrix, range == 2);
            }
            _ => {}
        }
    }
    (t.display_width, t.display_height) = (t.width, t.height);
    if dw > 0 && dh > 0 {
        if unit == 0 {
            (t.display_width, t.display_height) = (u32_of(dw), u32_of(dh));
        } else if t.height > 0 {
            // An aspect ratio (or physical size): keep the height, scale
            // the width.
            let w = u128::from(t.height) * u128::from(dw) / u128::from(dh);
            t.display_width = u32::try_from(w).unwrap_or(0);
        }
    }
    Ok(())
}

fn parse_audio(data: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    for child in Children::new(data) {
        let (id, d) = child?;
        match id {
            ID_SAMPLING_FREQUENCY => {
                let f = ebml::float(d)?;
                t.sample_rate = if f.is_finite() && f > 0.0 && f <= 1e7 {
                    f.round() as u32
                } else {
                    0
                };
            }
            ID_CHANNELS => t.channels = u32_of(ebml::uint(d)?),
            _ => {}
        }
    }
    Ok(())
}

/// Parses one `TrackEntry`; `None` for disabled tracks and tracks without
/// a number.
pub fn parse_track_entry(data: &[u8]) -> Result<Option<WebmTrack>, DemuxError> {
    let mut t = TrackInfo {
        default: true,
        ..TrackInfo::default()
    };
    let (mut enabled, mut track_type, mut codec_id) = (true, 0, String::new());
    let (mut encoded, mut default_duration_ns) = (false, None);
    let (mut video, mut audio) = (None, None);
    for child in Children::new(data) {
        let (id, d) = child?;
        match id {
            ID_TRACK_NUMBER => t.id = ebml::uint(d)?,
            ID_TRACK_TYPE => track_type = ebml::uint(d)?,
            ID_FLAG_ENABLED => enabled = ebml::uint(d)? != 0,
            ID_FLAG_DEFAULT => t.default = ebml::uint(d)? != 0,
            ID_CODEC_ID => codec_id = ebml::string(d),
            ID_CODEC_PRIVATE => t.codec_private = d.to_vec(),
            ID_CODEC_DELAY => t.codec_delay_us = ns_to_us(ebml::uint(d)?),
            ID_SEEK_PRE_ROLL => t.seek_preroll_us = ns_to_us(ebml::uint(d)?),
            ID_DEFAULT_DURATION => default_duration_ns = Some(ebml::uint(d)?).filter(|&d| d > 0),
            ID_VIDEO => video = Some(d),
            ID_AUDIO => audio = Some(d),
            ID_CONTENT_ENCODINGS => encoded = true,
            _ => {}
        }
    }
    if !enabled || t.id == 0 {
        return Ok(None);
    }
    t.kind = match track_type {
        1 => TrackKind::Video,
        2 => TrackKind::Audio,
        _ => TrackKind::Other,
    };
    if let Some(d) = video.filter(|_| t.kind == TrackKind::Video) {
        parse_video(d, &mut t)?;
    }
    if let Some(d) = audio.filter(|_| t.kind == TrackKind::Audio) {
        parse_audio(d, &mut t)?;
    }
    t.codec = codec_from_id(&codec_id);
    let kind_matches = match t.codec {
        TrackCodec::Video(_) => t.kind == TrackKind::Video,
        TrackCodec::Opus | TrackCodec::Vorbis | TrackCodec::Aac | TrackCodec::Mp3 => {
            t.kind == TrackKind::Audio
        }
        TrackCodec::Unsupported(_) => true,
    };
    if encoded {
        t.codec = TrackCodec::Unsupported("encrypted or compressed track".into());
    } else if !kind_matches {
        t.codec = TrackCodec::Unsupported(format!("{codec_id} in a track of another type"));
    }
    Ok(Some(WebmTrack {
        info: t,
        default_duration_ns,
    }))
}

/// Parses `Tracks` data: enabled tracks with distinct numbers, at most
/// [`MAX_TRACKS`].
pub fn parse_tracks(data: &[u8]) -> Result<Vec<WebmTrack>, DemuxError> {
    let mut tracks: Vec<WebmTrack> = Vec::new();
    for child in Children::new(data) {
        let (id, d) = child?;
        if id != ID_TRACK_ENTRY {
            continue;
        }
        if let Some(t) = parse_track_entry(d)?
            && tracks.len() < MAX_TRACKS
            && !tracks.iter().any(|o| o.info.id == t.info.id)
        {
            tracks.push(t);
        }
    }
    Ok(tracks)
}

/// One cue: a track's keyframe time and the Cluster holding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuePoint {
    /// Time in ticks.
    pub time: u64,
    /// Track number.
    pub track: u64,
    /// The Cluster's offset from the Segment's data start.
    pub cluster_position: u64,
}

/// Parses `Cues` data, sorted by time; at most [`MAX_CUES`] (later ones
/// are dropped).
pub fn parse_cues(data: &[u8]) -> Result<Vec<CuePoint>, DemuxError> {
    let mut cues = Vec::new();
    'points: for child in Children::new(data) {
        let (id, d) = child?;
        if id != ID_CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut positions = Vec::new();
        for c in Children::new(d) {
            let (id, v) = c?;
            match id {
                ID_CUE_TIME => time = Some(ebml::uint(v)?),
                ID_CUE_TRACK_POSITIONS => {
                    let (mut track, mut pos) = (None, None);
                    for p in Children::new(v) {
                        let (id, v) = p?;
                        match id {
                            ID_CUE_TRACK => track = Some(ebml::uint(v)?),
                            ID_CUE_CLUSTER_POSITION => pos = Some(ebml::uint(v)?),
                            _ => {}
                        }
                    }
                    if let (Some(t), Some(p)) = (track, pos) {
                        positions.push((t, p));
                    }
                }
                _ => {}
            }
        }
        let Some(time) = time else { continue };
        for (track, cluster_position) in positions {
            if cues.len() >= MAX_CUES {
                break 'points;
            }
            cues.push(CuePoint {
                time,
                track,
                cluster_position,
            });
        }
    }
    cues.sort_by_key(|c| c.time);
    Ok(cues)
}

/// Parses `SeekHead` data: `(element ID, position relative to the
/// Segment's data)` pairs.
pub fn parse_seek_head(data: &[u8]) -> Result<Vec<(u32, u64)>, DemuxError> {
    let mut out = Vec::new();
    for child in Children::new(data) {
        let (id, d) = child?;
        if id != ID_SEEK {
            continue;
        }
        let (mut seek_id, mut pos) = (None, None);
        for c in Children::new(d) {
            let (id, v) = c?;
            match id {
                ID_SEEK_ID => seek_id = u32::try_from(ebml::uint(v)?).ok(),
                ID_SEEK_POSITION => pos = Some(ebml::uint(v)?),
                _ => {}
            }
        }
        if let (Some(i), Some(p)) = (seek_id, pos) {
            out.push((i, p));
        }
    }
    Ok(out)
}

/// A `Block`/`SimpleBlock`'s header: track number, timecode relative to
/// the Cluster, flags and header length. `Ok(None)` if `data` is too short.
pub fn parse_block_header(data: &[u8]) -> Result<Option<(u64, i16, u8, usize)>, DemuxError> {
    let Some((track, len)) = ebml::read_uvint(data)? else {
        return Ok(None);
    };
    let Some(rest) = data.get(len..len + 3) else {
        return Ok(None);
    };
    Ok(Some((
        track,
        i16::from_be_bytes([rest[0], rest[1]]),
        rest[2],
        len + 3,
    )))
}

/// A parsed `Block`/`SimpleBlock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Track number.
    pub track: u64,
    /// Timecode relative to the Cluster's, in ticks.
    pub timecode: i16,
    /// Flags (SimpleBlock: 0x80 keyframe, 0x08 invisible, 0x01
    /// discardable; 0x06 lacing).
    pub flags: u8,
    /// The frames' byte ranges in the block's data (one unless laced).
    pub frames: Vec<Range<usize>>,
}

impl Block {
    /// SimpleBlock keyframe flag.
    pub fn keyframe(&self) -> bool {
        self.flags & 0x80 != 0
    }
}

/// Parses a `Block`/`SimpleBlock`'s data, including Xiph, fixed-size and
/// EBML lacing.
pub fn parse_block(data: &[u8]) -> Result<Block, DemuxError> {
    let truncated = || corrupt("truncated block");
    let (track, timecode, flags, mut pos) = parse_block_header(data)?.ok_or_else(truncated)?;
    let lacing = (flags >> 1) & 3;
    let mut frames = Vec::new();
    if lacing == 0 {
        frames.push(pos..data.len());
    } else {
        let count = usize::from(*data.get(pos).ok_or_else(truncated)?) + 1;
        pos += 1;
        // Sizes of all frames but the last (which gets the rest).
        let mut sizes = Vec::with_capacity(count - 1);
        match lacing {
            // Xiph: each size is a run of 255s plus a final byte < 255.
            1 => {
                for _ in 1..count {
                    let mut size = 0usize;
                    loop {
                        let b = *data.get(pos).ok_or_else(truncated)?;
                        pos += 1;
                        size += usize::from(b);
                        if b != 255 {
                            break;
                        }
                    }
                    sizes.push(size);
                }
            }
            // Fixed: equal sizes.
            2 => {
                let rest = data.len() - pos;
                if !rest.is_multiple_of(count) {
                    return Err(corrupt("fixed lacing does not divide the block"));
                }
                sizes.resize(count - 1, rest / count);
            }
            // EBML: the first size, then signed differences.
            _ => {
                if count > 1 {
                    let (first, len) = ebml::read_uvint(&data[pos..])?.ok_or_else(truncated)?;
                    pos += len;
                    let mut size = i64::try_from(first).map_err(|_| truncated())?;
                    sizes.push(usize::try_from(size).map_err(|_| truncated())?);
                    for _ in 2..count {
                        let (delta, len) = ebml::read_svint(&data[pos..])?.ok_or_else(truncated)?;
                        pos += len;
                        size = size
                            .checked_add(delta)
                            .filter(|&s| s >= 0)
                            .ok_or_else(|| corrupt("negative EBML lace size"))?;
                        sizes.push(usize::try_from(size).map_err(|_| truncated())?);
                    }
                }
            }
        }
        for size in sizes {
            let end = pos
                .checked_add(size)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| corrupt("lace larger than its block"))?;
            frames.push(pos..end);
            pos = end;
        }
        frames.push(pos..data.len());
    }
    Ok(Block {
        track,
        timecode,
        flags,
        frames,
    })
}

// ---------------------------------------------------------------------------
// File driver.

/// The Cluster the cursor is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cluster {
    /// Its Timestamp (ticks).
    ts: i64,
    /// Where its data ends (`None`: unknown size).
    end: Option<u64>,
}

/// Where the next element is read: everything needed to restart there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    pos: u64,
    cluster: Option<Cluster>,
}

/// A block position a seek may land on, with its time in ticks.
type Hit = (Cursor, i64);

/// A block found by [`WebmDemuxer::step`].
#[derive(Debug)]
struct Found {
    /// The cursor at the block's element (to seek back to it).
    at: Cursor,
    track: u64,
    /// Absolute time in ticks.
    ts: i64,
    keyframe: bool,
    /// The data and frames (not read when scanning).
    body: Option<Body>,
}

#[derive(Debug)]
struct Body {
    data: Vec<u8>,
    frames: Vec<Range<usize>>,
    /// BlockDuration in ticks.
    duration: Option<u64>,
    discard_padding_ns: i64,
}

/// An I/O failure or a malformed file.
#[derive(Debug)]
enum Fail {
    Io(io::Error),
    Bad(DemuxError),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Io(e)
    }
}

impl From<DemuxError> for Fail {
    fn from(e: DemuxError) -> Self {
        Fail::Bad(e)
    }
}

fn header_fail(f: Fail) -> DemuxError {
    match f {
        Fail::Io(e) => header_io_error(&e),
        Fail::Bad(e) => e,
    }
}

/// Header bytes read to parse an element header or a block's header.
const PEEK: usize = 16;
/// Most top-level elements looked at before the first Cluster.
const MAX_LEVEL1: usize = 100_000;
/// Most cluster starts a seek tries before scanning from the first.
const SEEK_TRIES: usize = 16;

/// The element header at `pos` (`None` at the end of the source).
fn header_at<S: io::Read + io::Seek>(
    input: &mut Input<S>,
    pos: u64,
) -> Result<Option<ElementHeader>, Fail> {
    let mut buf = [0u8; ebml::MAX_HEADER_LEN];
    let n = input.read_at(pos, &mut buf)?;
    Ok(ebml::element_header(&buf[..n])?)
}

/// `pos + len`, or `Corrupt` on overflow.
fn add(pos: u64, len: u64) -> Result<u64, DemuxError> {
    pos.checked_add(len)
        .ok_or_else(|| corrupt("element offset overflows"))
}

/// The WebM/Matroska file demuxer.
pub struct WebmDemuxer {
    input: Input<Box<dyn ReadSeek>>,
    tracks: Vec<TrackInfo>,
    /// `DefaultDuration` per track (parallel to `tracks`).
    default_durations: Vec<Option<u64>>,
    /// Nanoseconds per tick.
    scale_ns: u64,
    duration_us: Option<i64>,
    /// Offset of the Segment's data (Cues and SeekHead positions are
    /// relative to it).
    segment_start: u64,
    segment_end: Option<u64>,
    first_cluster: Option<u64>,
    cues: Vec<CuePoint>,
    cursor: Cursor,
    /// Frames of a laced block not returned yet.
    pending: VecDeque<Packet>,
    ended: bool,
}

impl std::fmt::Debug for WebmDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebmDemuxer")
            .field("tracks", &self.tracks)
            .field("duration_us", &self.duration_us)
            .field("cues", &self.cues.len())
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl WebmDemuxer {
    /// Reads the headers (EBML header, Info, Tracks, Cues).
    pub fn open(source: Box<dyn ReadSeek>) -> Result<Self, DemuxError> {
        let mut input = Input::new(source);
        let truncated = || DemuxError::Unsupported("truncated".into());
        let h = header_at(&mut input, 0)
            .map_err(header_fail)?
            .ok_or_else(truncated)?;
        if h.id != ID_EBML {
            return Err(DemuxError::Unsupported("not a WebM file".into()));
        }
        let size = h
            .size
            .filter(|&s| s <= 4096)
            .ok_or_else(|| corrupt("invalid EBML header size"))?;
        let data = input
            .read_vec_at(h.header_len as u64, size as usize)
            .map_err(|e| header_io_error(&e))?;
        ebml::parse_ebml_header(&data)?;
        let mut pos = h.header_len as u64 + size;
        // The Segment, possibly after Void elements.
        let segment = loop {
            let h = header_at(&mut input, pos)
                .map_err(header_fail)?
                .ok_or_else(truncated)?;
            if h.id == ID_SEGMENT {
                break h;
            }
            let size = h
                .size
                .ok_or_else(|| corrupt("unknown-size element before the Segment"))?;
            pos = add(add(pos, h.header_len as u64)?, size)?;
            if pos > 1 << 20 {
                return Err(corrupt("no Segment"));
            }
        };
        let segment_start = add(pos, segment.header_len as u64)?;
        let segment_end = match segment.size {
            Some(s) => Some(add(segment_start, s)?),
            None => None,
        };
        let mut d = WebmDemuxer {
            input,
            tracks: Vec::new(),
            default_durations: Vec::new(),
            scale_ns: DEFAULT_TIMESTAMP_SCALE,
            duration_us: None,
            segment_start,
            segment_end,
            first_cluster: None,
            cues: Vec::new(),
            cursor: Cursor {
                pos: segment_start,
                cluster: None,
            },
            pending: VecDeque::new(),
            ended: false,
        };
        d.read_headers()?;
        if d.tracks.is_empty() {
            return Err(DemuxError::Unsupported("no tracks".into()));
        }
        match d.first_cluster {
            Some(c) => d.cursor.pos = c,
            None => d.ended = true,
        }
        Ok(d)
    }

    /// Reads the level-1 elements up to the first Cluster, then the ones
    /// the SeekHead points to that were not seen.
    fn read_headers(&mut self) -> Result<(), DemuxError> {
        let mut pos = self.segment_start;
        let mut seen = Vec::new();
        let mut seek = Vec::new();
        for _ in 0..MAX_LEVEL1 {
            if self.segment_end.is_some_and(|e| pos >= e) {
                break;
            }
            let Some(h) = header_at(&mut self.input, pos).map_err(header_fail)? else {
                break;
            };
            let data_start = add(pos, h.header_len as u64)?;
            match h.id {
                ID_CLUSTER => {
                    self.first_cluster = Some(pos);
                    break;
                }
                ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CUES if !seen.contains(&h.id) => {
                    match self.read_level1(h, data_start, &mut seek) {
                        Ok(()) => seen.push(h.id),
                        // Cues are optional: without them seeking scans.
                        Err(e) if h.id == ID_CUES && e != DemuxError::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                ID_EBML | ID_SEGMENT => break,
                _ => {}
            }
            let size = h
                .size
                .ok_or_else(|| corrupt("unknown-size header element"))?;
            pos = add(data_start, size)?;
        }
        for id in [ID_INFO, ID_TRACKS, ID_CUES] {
            if seen.contains(&id) {
                continue;
            }
            let Some(&(_, rel)) = seek.iter().find(|(i, _)| *i == id) else {
                continue;
            };
            let r = (|| {
                let pos = add(self.segment_start, rel)?;
                let h = header_at(&mut self.input, pos)
                    .map_err(header_fail)?
                    .ok_or_else(|| DemuxError::Unsupported("truncated".into()))?;
                if h.id != id {
                    return Err(corrupt("SeekHead points to the wrong element"));
                }
                self.read_level1(h, add(pos, h.header_len as u64)?, &mut Vec::new())
            })();
            match r {
                Ok(()) => seen.push(id),
                Err(e) if id == ID_CUES && e != DemuxError::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if !seen.contains(&ID_TRACKS) {
            return Err(DemuxError::Unsupported(if self.first_cluster.is_some() {
                "no Tracks element".into()
            } else {
                "truncated".into()
            }));
        }
        Ok(())
    }

    /// Reads and applies one header element.
    fn read_level1(
        &mut self,
        h: ElementHeader,
        data_start: u64,
        seek: &mut Vec<(u32, u64)>,
    ) -> Result<(), DemuxError> {
        let size = h
            .size
            .ok_or_else(|| corrupt("unknown-size header element"))?;
        if size > MAX_HEADER_BYTES {
            return Err(corrupt("header element too large"));
        }
        let data = self
            .input
            .read_vec_at(data_start, size as usize)
            .map_err(|e| header_io_error(&e))?;
        match h.id {
            ID_SEEK_HEAD => seek.extend(parse_seek_head(&data)?),
            ID_INFO => {
                let info = parse_info(&data)?;
                self.scale_ns = info.timestamp_scale;
                self.duration_us = info.duration.and_then(|d| {
                    let us = d * info.timestamp_scale as f64 / 1000.0;
                    (us.is_finite() && us < 9e18).then_some(us as i64)
                });
            }
            ID_TRACKS => {
                let tracks = parse_tracks(&data)?;
                self.default_durations = tracks.iter().map(|t| t.default_duration_ns).collect();
                self.tracks = tracks.into_iter().map(|t| t.info).collect();
            }
            ID_CUES => self.cues = parse_cues(&data)?,
            _ => {}
        }
        Ok(())
    }

    fn ticks_to_us(&self, ticks: i64) -> i64 {
        scale(ticks, self.scale_ns, 1000)
    }

    /// Index of a track whose packets we produce.
    fn playable(&self, track: u64) -> Option<usize> {
        self.tracks
            .iter()
            .position(|t| t.id == track && t.codec.supported())
    }

    /// Reads elements from the cursor until a block of a playable track
    /// (`Ok(None)` at the end). With `scan`, only block headers are read.
    /// The cursor moves past each element once it was read completely.
    fn step(&mut self, scan: bool) -> Result<Option<Found>, Fail> {
        loop {
            let mut cur = self.cursor;
            if cur
                .cluster
                .is_some_and(|c| c.end.is_some_and(|e| cur.pos >= e))
            {
                cur.cluster = None;
            }
            if self.segment_end.is_some_and(|e| cur.pos >= e) {
                return Ok(None);
            }
            let Some(h) = header_at(&mut self.input, cur.pos)? else {
                return Ok(None);
            };
            let data_start = add(cur.pos, h.header_len as u64)?;
            let end = match h.size {
                Some(s) => Some(add(data_start, s)?),
                None => None,
            };
            match (h.id, cur.cluster) {
                (ID_CLUSTER, _) => {
                    cur.cluster = Some(Cluster { ts: 0, end });
                    cur.pos = data_start;
                }
                (ID_TIMESTAMP, Some(c)) => {
                    let size = h
                        .size
                        .filter(|&s| s <= 8)
                        .ok_or_else(|| corrupt("invalid Cluster Timestamp"))?;
                    let d = self.input.read_vec_at(data_start, size as usize)?;
                    let ts = i64::try_from(ebml::uint(&d)?)
                        .map_err(|_| corrupt("Cluster Timestamp out of range"))?;
                    cur.cluster = Some(Cluster { ts, ..c });
                    cur.pos = data_start + size;
                }
                (ID_SIMPLE_BLOCK | ID_BLOCK_GROUP, Some(c)) => {
                    let (Some(size), Some(end)) = (h.size, end) else {
                        return Err(corrupt("unknown-size block").into());
                    };
                    let at = cur;
                    cur.pos = end;
                    let found = if size > (MAX_PACKET_BYTES + 65536) as u64 {
                        Err(corrupt("block too large").into())
                    } else if h.id == ID_SIMPLE_BLOCK {
                        self.simple_block(data_start, size as usize, scan)
                    } else {
                        self.block_group(data_start, size as usize, scan)
                    };
                    match found {
                        // Retry the element on the next call.
                        Err(Fail::Io(e)) => return Err(Fail::Io(e)),
                        // Skip a malformed block.
                        Err(e) => {
                            self.cursor = cur;
                            return Err(e);
                        }
                        Ok(found) => {
                            self.cursor = cur;
                            if let Some(mut f) = found {
                                f.at = at;
                                f.ts = c.ts.saturating_add(f.ts);
                                return Ok(Some(f));
                            }
                            continue;
                        }
                    }
                }
                // Chained segments are not supported: stop at the next.
                (ID_EBML | ID_SEGMENT, _) => return Ok(None),
                (id, _) => {
                    if is_level1(id) {
                        cur.cluster = None;
                    }
                    // An unknown-size element other than a Cluster cannot
                    // be skipped.
                    cur.pos = end.ok_or_else(|| corrupt("unknown-size element"))?;
                }
            }
            self.cursor = cur;
        }
    }

    /// A SimpleBlock's data at `start` (`None` if not a playable track).
    /// The returned `ts` is relative to the Cluster.
    fn simple_block(&mut self, start: u64, size: usize, scan: bool) -> Result<Option<Found>, Fail> {
        let unset = Cursor {
            pos: 0,
            cluster: None,
        };
        if scan {
            let mut buf = [0u8; PEEK];
            let n = self.input.read_at(start, &mut buf[..size.min(PEEK)])?;
            let (track, timecode, flags, _) =
                parse_block_header(&buf[..n])?.ok_or_else(|| corrupt("truncated block"))?;
            return Ok(self.playable(track).map(|_| Found {
                at: unset,
                track,
                ts: i64::from(timecode),
                keyframe: flags & 0x80 != 0,
                body: None,
            }));
        }
        let data = self.input.read_vec_at(start, size)?;
        let block = parse_block(&data)?;
        if self.playable(block.track).is_none() {
            return Ok(None);
        }
        Ok(Some(Found {
            at: unset,
            track: block.track,
            ts: i64::from(block.timecode),
            keyframe: block.keyframe(),
            body: Some(Body {
                data,
                frames: block.frames,
                duration: None,
                discard_padding_ns: 0,
            }),
        }))
    }

    /// A BlockGroup's data at `start` (`None` if not a playable track or
    /// without a Block). The returned `ts` is relative to the Cluster.
    fn block_group(&mut self, start: u64, size: usize, scan: bool) -> Result<Option<Found>, Fail> {
        let unset = Cursor {
            pos: 0,
            cluster: None,
        };
        let mut has_reference = false;
        if scan {
            // Walk the children's headers, reading only the Block's.
            let end = start + size as u64;
            let mut pos = start;
            let mut header = None;
            while pos < end {
                let Some(h) = header_at(&mut self.input, pos)? else {
                    break;
                };
                let data_start = add(pos, h.header_len as u64)?;
                let child_size = h
                    .size
                    .ok_or_else(|| corrupt("unknown size in a BlockGroup"))?;
                match h.id {
                    ID_BLOCK => {
                        let mut buf = [0u8; PEEK];
                        let len = child_size.min(PEEK as u64) as usize;
                        let n = self.input.read_at(data_start, &mut buf[..len])?;
                        header = parse_block_header(&buf[..n])?;
                    }
                    ID_REFERENCE_BLOCK => has_reference = true,
                    _ => {}
                }
                pos = add(data_start, child_size)?;
            }
            let Some((track, timecode, _, _)) = header else {
                return Ok(None);
            };
            return Ok(self.playable(track).map(|_| Found {
                at: unset,
                track,
                ts: i64::from(timecode),
                keyframe: !has_reference,
                body: None,
            }));
        }
        let data = self.input.read_vec_at(start, size)?;
        let (mut block, mut duration, mut discard_padding_ns) = (None, None, 0);
        for child in Children::new(&data) {
            let (id, d) = child?;
            match id {
                ID_BLOCK => block = Some((parse_block(d)?, d)),
                ID_BLOCK_DURATION => duration = Some(ebml::uint(d)?),
                ID_REFERENCE_BLOCK => has_reference = true,
                ID_DISCARD_PADDING => discard_padding_ns = ebml::int(d)?,
                _ => {}
            }
        }
        let Some((block, bytes)) = block else {
            return Ok(None);
        };
        if self.playable(block.track).is_none() {
            return Ok(None);
        }
        Ok(Some(Found {
            at: unset,
            track: block.track,
            ts: i64::from(block.timecode),
            keyframe: !has_reference,
            body: Some(Body {
                data: bytes.to_vec(),
                frames: block.frames,
                duration,
                discard_padding_ns,
            }),
        }))
    }

    /// Turns a block into packets (one per laced frame) in `pending`.
    fn push_packets(&mut self, f: Found) {
        let Some(body) = f.body else { return };
        let Some(idx) = self.playable(f.track) else {
            return;
        };
        let default_us = self.default_durations[idx].map(ns_to_us);
        let base = self.ticks_to_us(f.ts);
        let block_duration = body
            .duration
            .and_then(|d| i64::try_from(d).ok())
            .map(|d| self.ticks_to_us(d));
        let n = body.frames.len();
        let mut data = body.data;
        for (i, range) in body.frames.into_iter().enumerate() {
            let last = i + 1 == n;
            let (pts, duration) = if n == 1 {
                (base, block_duration.or(default_us))
            } else {
                let offset = default_us.map_or(0, |d| d.saturating_mul(i as i64));
                (base.saturating_add(offset), default_us)
            };
            let frame = if n == 1 {
                // Reuse the block's buffer for the common unlaced case.
                data.truncate(range.end);
                data.drain(..range.start);
                std::mem::take(&mut data)
            } else {
                data[range].to_vec()
            };
            self.pending.push_back(Packet {
                track: f.track,
                pts_us: pts,
                duration_us: duration.and_then(|d| u32::try_from(d).ok()),
                keyframe: f.keyframe,
                data: frame,
                discard_padding_us: if last {
                    body.discard_padding_ns / 1000
                } else {
                    0
                },
                config: None,
            });
        }
    }

    /// Cluster starts to try for a seek to `target` ticks, ascending; the
    /// first cluster is always first.
    fn seek_starts(
        &mut self,
        first: u64,
        target: i64,
        reference: Option<u64>,
    ) -> Result<Vec<u64>, Fail> {
        let mut starts = vec![first];
        if !self.cues.is_empty() {
            let track = reference.filter(|r| self.cues.iter().any(|c| c.track == *r));
            for c in &self.cues {
                if i64::try_from(c.time).map_or(true, |t| t > target) {
                    break;
                }
                if track.is_none_or(|r| c.track == r)
                    && let Some(pos) = self.segment_start.checked_add(c.cluster_position)
                    && starts.last() != Some(&pos)
                {
                    starts.push(pos);
                }
            }
            return Ok(starts);
        }
        // No Cues: walk the Cluster headers, reading each Timestamp and
        // skipping by size.
        let mut pos = first;
        loop {
            if self.segment_end.is_some_and(|e| pos >= e) {
                break;
            }
            let Some(h) = header_at(&mut self.input, pos)? else {
                break;
            };
            let data_start = add(pos, h.header_len as u64)?;
            if h.id == ID_CLUSTER {
                let ts = self.cluster_timestamp(data_start, h.size)?;
                if ts.is_some_and(|t| t > target) {
                    break;
                }
                if pos != first {
                    starts.push(pos);
                    if starts.len() > 4 * SEEK_TRIES {
                        starts.drain(1..=2 * SEEK_TRIES);
                    }
                }
            } else if h.id == ID_EBML || h.id == ID_SEGMENT {
                break;
            }
            // An unknown-size Cluster cannot be skipped: the block scan
            // goes on from the last start.
            let Some(size) = h.size else { break };
            pos = add(data_start, size)?;
        }
        Ok(starts)
    }

    /// The Timestamp among a Cluster's first children.
    fn cluster_timestamp(&mut self, start: u64, size: Option<u64>) -> Result<Option<i64>, Fail> {
        let end = size.map_or(u64::MAX, |s| start.saturating_add(s));
        let mut pos = start;
        for _ in 0..8 {
            if pos >= end {
                break;
            }
            let Some(h) = header_at(&mut self.input, pos)? else {
                break;
            };
            let data_start = add(pos, h.header_len as u64)?;
            match (h.id, h.size) {
                (ID_TIMESTAMP, Some(s)) if s <= 8 => {
                    let d = self.input.read_vec_at(data_start, s as usize)?;
                    return Ok(i64::try_from(ebml::uint(&d)?).ok());
                }
                (ID_SIMPLE_BLOCK | ID_BLOCK_GROUP, _) | (_, None) => break,
                (_, Some(s)) => pos = add(data_start, s)?,
            }
        }
        Ok(None)
    }

    /// Scans blocks from `start` for the last reference-track keyframe at
    /// or before `target` (with `after`, also the first one after it).
    fn scan_from(
        &mut self,
        start: u64,
        target: i64,
        reference: Option<u64>,
        after: bool,
    ) -> Result<(Option<Hit>, Option<Hit>), DemuxError> {
        self.cursor = Cursor {
            pos: start,
            cluster: None,
        };
        let (mut best, mut first_after) = (None, None);
        loop {
            let f = match self.step(true) {
                Ok(Some(f)) => f,
                Ok(None) | Err(Fail::Bad(_)) => break,
                Err(Fail::Io(e)) => match stream_io_error(&e) {
                    Ok(()) => break,
                    Err(e) => return Err(e),
                },
            };
            if reference.is_some_and(|r| f.track != r) {
                continue;
            }
            let usable = f.keyframe || reference.is_none();
            if f.ts > target {
                if !after || best.is_some() {
                    break;
                }
                if usable {
                    first_after = Some((f.at, f.ts));
                    break;
                }
                continue;
            }
            if usable {
                best = Some((f.at, f.ts));
            }
        }
        Ok((best, first_after))
    }

    fn seek_inner(&mut self, target_us: i64) -> Result<i64, DemuxError> {
        let Some(first) = self.first_cluster else {
            self.ended = true;
            return Ok(0);
        };
        let target = scale(target_us, 1000, self.scale_ns);
        let reference = self
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video && t.codec.supported())
            .map(|t| t.id);
        let starts = self
            .seek_starts(first, target, reference)
            .map_err(|f| match f {
                Fail::Io(e) => stream_io_error(&e)
                    .err()
                    .unwrap_or_else(|| corrupt("truncated")),
                Fail::Bad(e) => e,
            });
        // A broken Cluster walk still allows scanning from the start.
        let starts = match starts {
            Err(DemuxError::Interrupted) => return Err(DemuxError::Interrupted),
            Err(DemuxError::Network(m)) => return Err(DemuxError::Network(m)),
            Err(_) => vec![first],
            Ok(s) => s,
        };
        let tries = starts
            .iter()
            .rev()
            .take(SEEK_TRIES)
            .copied()
            .collect::<Vec<_>>();
        for start in tries
            .into_iter()
            .chain((starts.len() > SEEK_TRIES).then_some(first))
        {
            let at_first = start == first;
            let (best, after) = self.scan_from(start, target, reference, at_first)?;
            if let Some((cur, ts)) = best.or(if at_first { after } else { None }) {
                self.cursor = cur;
                return Ok(self.ticks_to_us(ts));
            }
            if at_first {
                break;
            }
        }
        // Nothing to play from: start over.
        self.cursor = Cursor {
            pos: first,
            cluster: None,
        };
        Ok(0)
    }
}

impl Demuxer for WebmDemuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn duration_us(&self) -> Option<i64> {
        self.duration_us
    }

    fn next_packet(&mut self) -> Result<Option<Packet>, DemuxError> {
        loop {
            if let Some(p) = self.pending.pop_front() {
                return Ok(Some(p));
            }
            if self.ended {
                return Ok(None);
            }
            match self.step(false) {
                Ok(Some(f)) => self.push_packets(f),
                Ok(None) => self.ended = true,
                Err(Fail::Io(e)) => {
                    stream_io_error(&e)?;
                    self.ended = true;
                }
                Err(Fail::Bad(e)) => return Err(e),
            }
        }
    }

    fn seek(&mut self, target_us: i64) -> Result<i64, DemuxError> {
        let saved = (self.cursor, std::mem::take(&mut self.pending), self.ended);
        self.ended = false;
        let r = self.seek_inner(target_us);
        if r.is_err() {
            (self.cursor, self.pending, self.ended) = saved;
        }
        r
    }
}

#[cfg(test)]
mod tests;
