//! Demuxers for WebM/Matroska and MP4 (ISO BMFF) (docs/design-media.md §4,
//! D7): our own parsers, `forbid(unsafe_code)`, bounded everywhere.
//!
//! The parsers are split in two layers:
//!
//! - **Slice parsers** ([`ebml`], the pure functions of [`webm`] and
//!   [`mp4`]): element/box headers, `Info`/`Tracks`/`Cues`, Blocks with
//!   lacing, `moov` and its sample tables. They take byte slices, never do
//!   I/O and never panic, so the MSE byte-stream driver (M3) can reuse them
//!   on appended chunks.
//! - **File drivers** ([`webm::WebmDemuxer`], [`mp4::Mp4Demuxer`]): thin
//!   readers over a [`ReadSeek`] (the player's progressive download) that
//!   read headers up front and then one block/sample at a time.
//!
//! Everything read is untrusted. Lengths from the file are checked against
//! the caps below before anything is read into memory, and a large read
//! grows its buffer as bytes actually arrive (a hostile length cannot make
//! us allocate memory the file does not back). Nesting is structural: each
//! level is its own function, nothing recurses on input.
//!
//! Reads interrupted by the player (`io::ErrorKind::Interrupted`) surface
//! as [`DemuxError::Interrupted`] and leave the demuxer where it was: the
//! next [`Demuxer::next_packet`] re-reads the packet it was reading, and
//! [`Demuxer::seek`] works as usual.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use crate::ring::video::{ColorInfo, ColorRange, Matrix, Primaries, Transfer};

pub mod aac;
pub mod avc;
pub mod ebml;
pub mod mp4;
#[doc(hidden)]
pub mod testmux;
pub mod webm;

/// Most bytes of headers we read into memory at once (a WebM `Info`,
/// `Tracks`, `Cues`, `SeekHead`, or an MP4 `moov`).
pub const MAX_HEADER_BYTES: u64 = 64 << 20;
/// Largest packet (one WebM Block/BlockGroup or one MP4 sample).
pub const MAX_PACKET_BYTES: usize = 16 << 20;
/// Most tracks per file (others are ignored).
pub const MAX_TRACKS: usize = 32;
/// Most samples per MP4 track.
pub const MAX_SAMPLES: usize = 4_000_000;
/// Most WebM cue points.
pub const MAX_CUES: usize = 1_000_000;

/// Video codecs the media process decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// VP8 (WebM `V_VP8`, MP4 `vp08`).
    Vp8,
    /// VP9 (WebM `V_VP9`, MP4 `vp09`).
    Vp9,
    /// AV1 (WebM `V_AV1`, MP4 `av01`).
    Av1,
    /// H.264 / AVC (MP4 `avc1`/`avc3`, WebM `V_MPEG4/ISO/AVC`): OS
    /// decoders only (milestone M4). `codec_private` is the `avcC` record.
    H264,
    /// H.265 / HEVC (MP4 `hvc1`/`hev1`): OS decoders only, where installed.
    /// `codec_private` is the `hvcC` record.
    Hevc,
}

impl VideoCodec {
    /// Whether only an OS decoder can play it (never bundled).
    pub fn needs_os_decoder(self) -> bool {
        matches!(self, VideoCodec::H264 | VideoCodec::Hevc)
    }
}

/// A track's codec.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TrackCodec {
    /// A video codec we decode.
    Video(VideoCodec),
    /// Opus (WebM `A_OPUS`, MP4 `Opus`).
    Opus,
    /// Vorbis (WebM `A_VORBIS`).
    Vorbis,
    /// AAC (MP4 `mp4a` with an AAC `esds`, WebM `A_AAC`): OS decoders
    /// only (milestone M4). `codec_private` is the `AudioSpecificConfig`.
    Aac,
    /// MP3 in MP4 (`mp4a` with object type 0x69/0x6B): symphonia.
    Mp3,
    /// Unsupported, e.g. "ac-3", "mp4v", "V_MPEG2", or a reason such as
    /// "encrypted". No packets are produced for it.
    Unsupported(String),
}

impl Default for TrackCodec {
    fn default() -> Self {
        TrackCodec::Unsupported(String::new())
    }
}

impl TrackCodec {
    /// Whether this build can decode the codec (packets are produced only
    /// for such tracks).
    pub fn supported(&self) -> bool {
        !matches!(self, TrackCodec::Unsupported(_))
    }
}

/// What a track carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TrackKind {
    /// Video.
    Video,
    /// Audio.
    Audio,
    /// Anything else (subtitles, metadata, ...).
    #[default]
    Other,
}

/// One track of a container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackInfo {
    /// WebM TrackNumber / MP4 track_ID (what [`Packet::track`] refers to).
    pub id: u64,
    /// Video, audio or other.
    pub kind: TrackKind,
    /// The codec.
    pub codec: TrackCodec,
    /// Codec setup data. WebM: CodecPrivate as is (Vorbis: the Xiph-laced
    /// headers). MP4: the `av1C`/`vpcC`/`avcC`/`hvcC` box payload (after
    /// the box header). Opus: always an RFC 7845 `OpusHead` (MP4's `dOps`
    /// is converted). AAC: the `AudioSpecificConfig`.
    pub codec_private: Vec<u8>,
    /// Coded (pixel) width, 0 if unknown or not video.
    pub width: u32,
    /// Coded (pixel) height, 0 if unknown or not video.
    pub height: u32,
    /// Display width (aspect); equals `width` if not signalled.
    pub display_width: u32,
    /// Display height (aspect); equals `height` if not signalled.
    pub display_height: u32,
    /// Colour description (defaults if not signalled).
    pub color: ColorInfo,
    /// Audio sample rate (0 for video).
    pub sample_rate: u32,
    /// Audio channels (0 for video).
    pub channels: u32,
    /// WebM CodecDelay in µs (0 otherwise).
    pub codec_delay_us: i64,
    /// WebM SeekPreRoll in µs (0 otherwise).
    pub seek_preroll_us: i64,
    /// The container marks the track as default (MP4: the first enabled
    /// track of its kind).
    pub default: bool,
}

impl TrackInfo {
    /// A video track with display size = coded size and default colours.
    pub fn video(id: u64, codec: VideoCodec, width: u32, height: u32) -> TrackInfo {
        TrackInfo {
            id,
            kind: TrackKind::Video,
            codec: TrackCodec::Video(codec),
            width,
            height,
            display_width: width,
            display_height: height,
            default: true,
            ..TrackInfo::default()
        }
    }

    /// An audio track.
    pub fn audio(
        id: u64,
        codec: TrackCodec,
        sample_rate: u32,
        channels: u32,
        codec_private: Vec<u8>,
    ) -> TrackInfo {
        TrackInfo {
            id,
            kind: TrackKind::Audio,
            codec,
            codec_private,
            sample_rate,
            channels,
            default: true,
            ..TrackInfo::default()
        }
    }
}

/// One compressed frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Packet {
    /// The [`TrackInfo::id`] it belongs to.
    pub track: u64,
    /// Presentation time, µs (MP4: dts + ctts offset + edit list shift).
    pub pts_us: i64,
    /// Duration, µs, when the container says.
    pub duration_us: Option<u32>,
    /// A random access point.
    pub keyframe: bool,
    /// The frame's bytes (at most [`MAX_PACKET_BYTES`]).
    pub data: Vec<u8>,
    /// WebM DiscardPadding in µs: audio to drop at the end (0 otherwise).
    pub discard_padding_us: i64,
    /// The track's configuration changed at this packet (MSE: a new
    /// initialization segment or `changeType()`): the decoder is set up
    /// again for it when the codec or its setup data differ.
    pub config: Option<std::sync::Arc<TrackInfo>>,
}

/// Why a container cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemuxError {
    /// Not this container, or a codec/feature we do not handle.
    Unsupported(String),
    /// The data is malformed.
    Corrupt(String),
    /// The source failed.
    Network(String),
    /// Read interrupted by the player (`io::ErrorKind::Interrupted`); the
    /// demuxer can continue.
    Interrupted,
}

impl fmt::Display for DemuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DemuxError::Unsupported(m) => write!(f, "unsupported media: {m}"),
            DemuxError::Corrupt(m) => write!(f, "corrupt media: {m}"),
            DemuxError::Network(m) => write!(f, "network error: {m}"),
            DemuxError::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl std::error::Error for DemuxError {}

impl From<DemuxError> for crate::decode::DecodeError {
    fn from(e: DemuxError) -> Self {
        use crate::decode::DecodeError as D;
        match e {
            DemuxError::Unsupported(m) => D::Unsupported(m),
            DemuxError::Corrupt(m) => D::Corrupt(m),
            DemuxError::Network(m) => D::Network(m),
            DemuxError::Interrupted => D::Interrupted,
        }
    }
}

/// A `Corrupt` error.
pub(crate) fn corrupt(what: &str) -> DemuxError {
    DemuxError::Corrupt(what.to_owned())
}

/// Maps an I/O error while reading headers.
pub(crate) fn header_io_error(e: &io::Error) -> DemuxError {
    match e.kind() {
        io::ErrorKind::Interrupted => DemuxError::Interrupted,
        io::ErrorKind::UnexpectedEof => DemuxError::Unsupported("truncated".into()),
        _ => DemuxError::Network(e.to_string()),
    }
}

/// Maps an I/O error while reading packets: `Ok(())` means the stream
/// ended (a truncated file plays up to where it stops).
pub(crate) fn stream_io_error(e: &io::Error) -> Result<(), DemuxError> {
    match e.kind() {
        io::ErrorKind::Interrupted => Err(DemuxError::Interrupted),
        io::ErrorKind::UnexpectedEof => Ok(()),
        _ => Err(DemuxError::Network(e.to_string())),
    }
}

/// A byte source the demuxers read: the player's `NetSource`, or a
/// `Cursor` in tests.
pub trait ReadSeek: Read + Seek + Send {}

impl<T: Read + Seek + Send> ReadSeek for T {}

/// A container demuxer.
pub trait Demuxer: Send {
    /// The tracks (all of them, including unsupported ones).
    fn tracks(&self) -> &[TrackInfo];
    /// Duration in µs, if the container says.
    fn duration_us(&self) -> Option<i64>;
    /// Next packet of any supported track in file order; `Ok(None)` at the
    /// end (or where a truncated file stops).
    fn next_packet(&mut self) -> Result<Option<Packet>, DemuxError>;
    /// Restricts [`Demuxer::next_packet`] to these tracks (the ones the
    /// player plays). The file demuxers read every supported track anyway.
    fn select(&mut self, _tracks: &[u64]) {}
    /// Positions so the next packets start at the last video keyframe (or,
    /// with no video track, the last packet) at or before `target_us`;
    /// returns that keyframe's time (the caller decodes from there and
    /// discards frames before the target). A target before the first
    /// keyframe positions at the first one.
    fn seek(&mut self, target_us: i64) -> Result<i64, DemuxError>;
}

/// A container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Container {
    /// WebM or Matroska.
    WebM,
    /// MP4 / ISO BMFF.
    Mp4,
}

/// Sniffs the first bytes (EBML magic 1A 45 DF A3 → WebM; an ISO BMFF
/// `ftyp` box first, or `moov`/`mdat`/`free`/`skip`/`wide` first → Mp4).
/// At least 8 bytes are needed for MP4.
pub fn sniff(head: &[u8]) -> Option<Container> {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(Container::WebM);
    }
    let kind = head.get(4..8)?;
    let size = u32::from_be_bytes(head.get(..4)?.try_into().ok()?);
    // Sizes 0 ("to the end") and 1 (64-bit) are valid; 2..7 cannot hold
    // a box header.
    if (2..8).contains(&size) {
        return None;
    }
    match kind {
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" => Some(Container::Mp4),
        _ => None,
    }
}

/// Sniffs `source` and opens the matching demuxer, reading all headers
/// (WebM `Info`/`Tracks`/`Cues`, the MP4 `moov`) up front.
pub fn open(mut source: Box<dyn ReadSeek>) -> Result<Box<dyn Demuxer>, DemuxError> {
    let mut input = Input::new(&mut *source);
    let mut head = [0u8; 16];
    let n = input
        .read_at(0, &mut head)
        .map_err(|e| header_io_error(&e))?;
    match sniff(&head[..n]) {
        Some(Container::WebM) => Ok(Box::new(webm::WebmDemuxer::open(source)?)),
        Some(Container::Mp4) => Ok(Box::new(mp4::Mp4Demuxer::open(source)?)),
        None if n < 8 => Err(DemuxError::Unsupported("truncated".into())),
        None => Err(DemuxError::Unsupported("not a WebM or MP4 file".into())),
    }
}

/// Positioned reads over a [`ReadSeek`], tracking where the source is so
/// sequential reads do not seek, and never retrying `Interrupted` (std's
/// `read_exact` would spin while the player holds the source interrupted).
pub(crate) struct Input<S> {
    inner: S,
    /// Position of `inner`; `None` after an error (unknown).
    at: Option<u64>,
}

/// Bytes a growing read adds at a time.
const READ_CHUNK: usize = 1 << 20;

impl<S: Read + Seek> Input<S> {
    pub(crate) fn new(inner: S) -> Self {
        Input { inner, at: None }
    }

    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if self.at != Some(pos) {
            self.at = None;
            self.inner.seek(SeekFrom::Start(pos))?;
            self.at = Some(pos);
        }
        Ok(())
    }

    /// Fills `buf` from `pos`; fewer bytes only at the end of the source.
    pub(crate) fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.seek(pos)?;
        let mut n = 0;
        while n < buf.len() {
            match self.inner.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k.min(buf.len() - n),
                Err(e) => {
                    self.at = None;
                    return Err(e);
                }
            }
        }
        self.at = pos.checked_add(n as u64);
        Ok(n)
    }

    /// The source's length (seeks to its end).
    pub(crate) fn len(&mut self) -> io::Result<u64> {
        self.at = None;
        let len = self.inner.seek(SeekFrom::End(0))?;
        self.at = Some(len);
        Ok(len)
    }

    /// Reads exactly `len` bytes at `pos` (`UnexpectedEof` if the source
    /// ends first), growing the buffer as bytes arrive.
    pub(crate) fn read_vec_at(&mut self, pos: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len.min(READ_CHUNK));
        let mut at = pos;
        while out.len() < len {
            let have = out.len();
            let want = (len - have).min(READ_CHUNK);
            out.resize(have + want, 0);
            let n = self.read_at(at, &mut out[have..])?;
            out.truncate(have + n);
            if n < want {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            at += n as u64;
        }
        Ok(out)
    }
}

/// `ticks * num / den` (a time-base conversion, e.g. ticks of a timescale
/// to µs) without overflow, saturated to `i64`; 0 if `den` is 0.
pub(crate) fn scale(ticks: i64, num: u64, den: u64) -> i64 {
    if den == 0 {
        return 0;
    }
    let v = i128::from(ticks) * i128::from(num) / i128::from(den);
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

/// A [`ColorInfo`] from ISO/IEC 23091-2 (CICP) codes, as WebM `Colour`,
/// MP4 `colr` (nclx) and `vpcC` carry them.
pub(crate) fn cicp_color(
    primaries: u64,
    transfer: u64,
    matrix: u64,
    full_range: bool,
) -> ColorInfo {
    ColorInfo {
        matrix: match matrix {
            1 => Matrix::Bt709,
            5 | 6 => Matrix::Bt601,
            9 => Matrix::Bt2020Ncl,
            _ => Matrix::Unspecified,
        },
        range: if full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        },
        transfer: match transfer {
            1 | 6 | 14 | 15 => Transfer::Bt709,
            13 => Transfer::Srgb,
            16 => Transfer::Pq,
            18 => Transfer::Hlg,
            _ => Transfer::Unspecified,
        },
        primaries: match primaries {
            1 => Primaries::Bt709,
            5 | 6 => Primaries::Bt601,
            9 => Primaries::Bt2020,
            _ => Primaries::Unspecified,
        },
    }
}

/// The CICP codes of a [`ColorInfo`] (`(primaries, transfer, matrix)`, 2 =
/// unspecified), for the test muxers.
pub(crate) fn color_cicp(c: &ColorInfo) -> (u8, u8, u8) {
    let primaries = match c.primaries {
        Primaries::Bt709 => 1,
        Primaries::Bt601 => 6,
        Primaries::Bt2020 => 9,
        Primaries::Unspecified => 2,
    };
    let transfer = match c.transfer {
        Transfer::Bt709 => 1,
        Transfer::Srgb => 13,
        Transfer::Pq => 16,
        Transfer::Hlg => 18,
        Transfer::Unspecified => 2,
    };
    let matrix = match c.matrix {
        Matrix::Bt709 => 1,
        Matrix::Bt601 => 6,
        Matrix::Bt2020Ncl => 9,
        Matrix::Unspecified => 2,
    };
    (primaries, transfer, matrix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_containers() {
        assert_eq!(
            sniff(&[0x1A, 0x45, 0xDF, 0xA3, 0x9F]),
            Some(Container::WebM)
        );
        assert_eq!(sniff(b"\0\0\0\x18ftypisom"), Some(Container::Mp4));
        assert_eq!(sniff(b"\0\0\0\x01mdat"), Some(Container::Mp4));
        assert_eq!(sniff(b"\0\0\0\x04ftyp"), None);
        assert_eq!(sniff(b"OggS\0\x02\0\0"), None);
        assert_eq!(sniff(b"ID3"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn open_rejects_garbage() {
        let r = open(Box::new(io::Cursor::new(
            b"hello world, not media".to_vec(),
        )));
        assert!(matches!(r, Err(DemuxError::Unsupported(_))));
        let r = open(Box::new(io::Cursor::new(Vec::new())));
        assert_eq!(r.err(), Some(DemuxError::Unsupported("truncated".into())));
    }

    #[test]
    fn cicp_mapping() {
        let c = cicp_color(9, 16, 9, false);
        assert_eq!(c.primaries, Primaries::Bt2020);
        assert_eq!(c.transfer, Transfer::Pq);
        assert_eq!(c.matrix, Matrix::Bt2020Ncl);
        assert_eq!(c.range, ColorRange::Limited);
        let c = cicp_color(1, 13, 5, true);
        assert_eq!(
            (c.primaries, c.transfer, c.matrix),
            (Primaries::Bt709, Transfer::Srgb, Matrix::Bt601)
        );
        assert_eq!(c.range, ColorRange::Full);
        assert_eq!(cicp_color(2, 2, 2, false), ColorInfo::default());
    }

    #[test]
    fn scale_saturates() {
        assert_eq!(scale(3, 1_000_000, 1000), 3000);
        assert_eq!(scale(i64::MAX, 1_000_000, 1), i64::MAX);
        assert_eq!(scale(-5, 1, 2), -2);
        assert_eq!(scale(5, 1, 0), 0);
    }
}
