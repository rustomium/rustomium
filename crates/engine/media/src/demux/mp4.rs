//! MP4 (ISO BMFF, ISO/IEC 14496-12): slice parsers for box headers and the
//! `moov` box with its sample tables, and [`Mp4Demuxer`], the file driver
//! over a [`ReadSeek`].
//!
//! The driver walks the top-level boxes to find `moov` (seeking past an
//! `mdat` that comes first: one range request for a file not prepared for
//! streaming), expands each track's sample table into a flat list, and then
//! reads samples merged across tracks by file offset, so reads are
//! sequential. Seeking is a lookup in those lists.
//!
//! Fragmented MP4 (`moov` with `mvex`, samples in `moof`/`traf`/`trun`)
//! is M3's: [`parse_moov`] reports [`Movie::fragmented`], and the fragment
//! parsers (`moof`, `tfhd`, `tfdt`, `trun` against `trex` defaults) will
//! sit next to [`parse_moov`], producing the same [`Sample`] lists for the
//! MSE driver. Until then a `moov` with `mvex` and no samples is
//! `Unsupported("fragmented MP4")`.

use std::io;

use super::{
    DemuxError, Demuxer, Input, MAX_HEADER_BYTES, MAX_PACKET_BYTES, MAX_SAMPLES, MAX_TRACKS,
    Packet, ReadSeek, TrackCodec, TrackInfo, TrackKind, VideoCodec, cicp_color, corrupt,
    header_io_error, scale, stream_io_error,
};

/// Most samples in all tracks of a file together.
pub const MAX_TOTAL_SAMPLES: usize = 2 * MAX_SAMPLES;
/// Most top-level boxes looked at to find `moov`.
const MAX_TOP_LEVEL_BOXES: usize = 100_000;

// ---------------------------------------------------------------------------
// Slice parsers.

/// A box header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    /// Four-character type.
    pub kind: [u8; 4],
    /// Total size including the header; `None` for "to the end of the
    /// file" (size 0).
    pub size: Option<u64>,
    /// Bytes of header (8, 16 with `largesize`, +16 for `uuid`).
    pub header_len: usize,
}

/// A box header at the start of `buf`: `Ok(None)` if more bytes are
/// needed (at most 32).
pub fn box_header(buf: &[u8]) -> Result<Option<BoxHeader>, DemuxError> {
    let Some(head) = buf.get(..8) else {
        return Ok(None);
    };
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    let (size, mut header_len) = match size32 {
        0 => (None, 8),
        1 => {
            let Some(large) = buf.get(8..16) else {
                return Ok(None);
            };
            let mut b = [0u8; 8];
            b.copy_from_slice(large);
            (Some(u64::from_be_bytes(b)), 16)
        }
        s => (Some(u64::from(s)), 8),
    };
    if &kind == b"uuid" {
        header_len += 16;
        if buf.len() < header_len {
            return Ok(None);
        }
    }
    if size.is_some_and(|s| s < header_len as u64) {
        return Err(corrupt("box smaller than its header"));
    }
    Ok(Some(BoxHeader {
        kind,
        size,
        header_len,
    }))
}

/// The child boxes in a box's payload: yields `(kind, payload)`. A box
/// running past its parent is an error (after which the iterator ends).
#[derive(Debug, Clone)]
pub struct Boxes<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Boxes<'a> {
    /// Iterates the boxes in `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Boxes { data, pos: 0 }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = Result<([u8; 4], &'a [u8]), DemuxError>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.data.get(self.pos..).filter(|r| !r.is_empty())?;
        let child = (|| {
            let h = box_header(rest)?.ok_or_else(|| corrupt("truncated box header"))?;
            let end = match h.size {
                None => rest.len(),
                Some(s) => usize::try_from(s)
                    .ok()
                    .filter(|&e| e <= rest.len())
                    .ok_or_else(|| corrupt("box larger than its parent"))?,
            };
            Ok((h.kind, &rest[h.header_len..end], end))
        })();
        match child {
            Ok((kind, payload, end)) => {
                self.pos += end;
                Some(Ok((kind, payload)))
            }
            Err(e) => {
                self.pos = self.data.len();
                Some(Err(e))
            }
        }
    }
}

/// The first child box of type `kind`.
pub(crate) fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>, DemuxError> {
    for b in Boxes::new(data) {
        let (k, payload) = b?;
        if &k == kind {
            return Ok(Some(payload));
        }
    }
    Ok(None)
}

/// Big-endian reads from a box payload; running out is `Corrupt`.
pub(crate) struct Bytes<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bytes<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Bytes { data, pos: 0 }
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], DemuxError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| corrupt("truncated box"))?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Result<(), DemuxError> {
        self.take(n).map(|_| ())
    }

    pub(crate) fn u8(&mut self) -> Result<u8, DemuxError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, DemuxError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, DemuxError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, DemuxError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    /// A FullBox's version (the flags are dropped).
    pub(crate) fn version(&mut self) -> Result<u8, DemuxError> {
        let v = self.u8()?;
        self.skip(3)?;
        Ok(v)
    }

    /// An entry count, checked against the bytes left for `entry_size`-byte
    /// entries (so a count never makes us allocate more than the box has).
    pub(crate) fn count(&mut self, entry_size: usize) -> Result<usize, DemuxError> {
        let n = self.u32()? as usize;
        let left = self.data.len() - self.pos;
        if n.checked_mul(entry_size).is_none_or(|b| b > left) {
            return Err(corrupt("table larger than its box"));
        }
        Ok(n)
    }

    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
}

/// A version-0/1 time box (`mvhd`, `mdhd`): `(timescale, duration)`, the
/// duration `None` if unknown (all ones) or zero.
fn parse_time_box(data: &[u8]) -> Result<(u32, Option<u64>), DemuxError> {
    let mut b = Bytes::new(data);
    let (timescale, duration) = if b.version()? == 1 {
        b.skip(16)?;
        (b.u32()?, b.u64()?)
    } else {
        b.skip(8)?;
        let (t, d) = (b.u32()?, b.u32()?);
        (
            t,
            if d == u32::MAX {
                u64::MAX
            } else {
                u64::from(d)
            },
        )
    };
    Ok((
        timescale,
        Some(duration).filter(|&d| d != 0 && d != u64::MAX),
    ))
}

/// One sample: where it is, its decode time and composition offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// File offset.
    pub offset: u64,
    /// Decode time in the track's timescale.
    pub dts: i64,
    /// Size in bytes.
    pub size: u32,
    /// Composition offset (pts − dts) in the track's timescale.
    pub cts_offset: i32,
}

/// One track of a `moov`.
#[derive(Debug, Clone, PartialEq)]
pub struct Mp4Track {
    /// The common description.
    pub info: TrackInfo,
    /// Media timescale (ticks per second), never 0.
    pub timescale: u32,
    /// Media duration in ticks, if known.
    pub duration: Option<u64>,
    /// Samples in decode order.
    pub samples: Vec<Sample>,
    /// 1-based numbers of sync samples, sorted (`None`: all are sync).
    pub sync: Option<Vec<u32>>,
    /// Edit list: media time shown at the start of the presentation.
    pub media_time: i64,
    /// Edit list: leading empty edit, µs.
    pub empty_edit_us: i64,
}

impl Mp4Track {
    /// Whether sample `i` (0-based) is a sync sample.
    pub fn is_sync(&self, i: usize) -> bool {
        self.sync
            .as_ref()
            .is_none_or(|s| u32::try_from(i + 1).is_ok_and(|n| s.binary_search(&n).is_ok()))
    }

    /// Presentation time of sample `i` in µs.
    pub fn pts_us(&self, i: usize) -> i64 {
        let s = self.samples[i];
        let t = s
            .dts
            .saturating_add(i64::from(s.cts_offset))
            .saturating_sub(self.media_time);
        scale(t, 1_000_000, u64::from(self.timescale)).saturating_add(self.empty_edit_us)
    }

    /// Duration of sample `i` in µs (to the next sample, or to the end of
    /// the track for the last one).
    pub fn duration_us(&self, i: usize) -> Option<u32> {
        let dts = self.samples[i].dts;
        let next = match self.samples.get(i + 1) {
            Some(n) => n.dts,
            None => i64::try_from(self.duration?).ok()?,
        };
        let d = next.checked_sub(dts).filter(|&d| d > 0)?;
        u32::try_from(scale(d, 1_000_000, u64::from(self.timescale))).ok()
    }

    /// The last sync sample presented at or before `target_us`.
    pub fn sync_at_or_before(&self, target_us: i64) -> Option<usize> {
        let mut best = None;
        match &self.sync {
            Some(sync) => {
                for &n in sync {
                    let i = n as usize - 1;
                    if i < self.samples.len() && self.pts_us(i) <= target_us {
                        best = Some(i);
                    }
                }
            }
            None => {
                for i in 0..self.samples.len() {
                    if self.pts_us(i) <= target_us {
                        best = Some(i);
                    }
                }
            }
        }
        best
    }

    /// The first sync sample.
    pub fn first_sync(&self) -> Option<usize> {
        match &self.sync {
            Some(s) => s
                .first()
                .map(|&n| n as usize - 1)
                .filter(|&i| i < self.samples.len()),
            None => (!self.samples.is_empty()).then_some(0),
        }
    }
}

/// A parsed `moov`.
#[derive(Debug, Clone, PartialEq)]
pub struct Movie {
    /// Movie timescale.
    pub timescale: u32,
    /// Movie duration in µs, if known (from `mvhd`, else the longest
    /// track).
    pub duration_us: Option<i64>,
    /// The tracks (at most [`MAX_TRACKS`]).
    pub tracks: Vec<Mp4Track>,
    /// `mvex` present: samples come in movie fragments.
    pub fragmented: bool,
}

/// Converts an MP4 `dOps` payload (big-endian) to an RFC 7845 `OpusHead`
/// (little-endian), as WebM's CodecPrivate carries it.
pub fn dops_to_opus_head(dops: &[u8]) -> Result<Vec<u8>, DemuxError> {
    let mut b = Bytes::new(dops);
    if b.u8()? != 0 {
        return Err(DemuxError::Unsupported("dOps version".into()));
    }
    let channels = b.u8()?;
    let pre_skip = b.u16()?;
    let rate = b.u32()?;
    let gain = b.u16()?;
    let family = b.u8()?;
    let mut head = Vec::with_capacity(21 + usize::from(channels));
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&rate.to_le_bytes());
    head.extend_from_slice(&gain.to_le_bytes());
    head.push(family);
    if family != 0 {
        head.push(b.u8()?);
        head.push(b.u8()?);
        head.extend_from_slice(b.take(usize::from(channels))?);
    }
    Ok(head)
}

fn fourcc(kind: &[u8; 4]) -> String {
    String::from_utf8_lossy(kind).trim_end().to_owned()
}

/// `vpcC` (version 1): colour from its CICP fields.
fn parse_vpcc_color(data: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    let mut b = Bytes::new(data);
    if b.version()? != 1 {
        return Ok(());
    }
    b.skip(2)?;
    let bits = b.u8()?;
    let (primaries, transfer, matrix) = (b.u8()?, b.u8()?, b.u8()?);
    t.color = cicp_color(
        u64::from(primaries),
        u64::from(transfer),
        u64::from(matrix),
        bits & 1 != 0,
    );
    Ok(())
}

/// `colr`: `nclx` (ISO) or `nclc` (QuickTime) colour; ICC profiles are
/// ignored.
fn parse_colr(data: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    let mut b = Bytes::new(data);
    let kind = b.take(4)?;
    if kind != b"nclx" && kind != b"nclc" {
        return Ok(());
    }
    let (primaries, transfer, matrix) = (b.u16()?, b.u16()?, b.u16()?);
    let full = kind == b"nclx" && b.u8()? & 0x80 != 0;
    t.color = cicp_color(
        u64::from(primaries),
        u64::from(transfer),
        u64::from(matrix),
        full,
    );
    Ok(())
}

/// The first `stsd` entry: codec, sizes, colour, codec setup.
fn parse_stsd(data: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    let mut b = Bytes::new(data);
    b.version()?;
    if b.u32()? == 0 {
        return Err(corrupt("empty stsd"));
    }
    let Some(entry) = Boxes::new(b.rest()).next() else {
        return Err(corrupt("empty stsd"));
    };
    let (kind, entry) = entry?;
    let codec = match &kind {
        b"av01" => TrackCodec::Video(VideoCodec::Av1),
        b"vp08" => TrackCodec::Video(VideoCodec::Vp8),
        b"vp09" => TrackCodec::Video(VideoCodec::Vp9),
        b"avc1" | b"avc3" => TrackCodec::Video(VideoCodec::H264),
        b"hvc1" | b"hev1" => TrackCodec::Video(VideoCodec::Hevc),
        b"Opus" => TrackCodec::Opus,
        // AAC or MP3, decided by the esds below.
        b"mp4a" => TrackCodec::Aac,
        b"encv" | b"enca" => TrackCodec::Unsupported("encrypted".into()),
        k => TrackCodec::Unsupported(fourcc(k)),
    };
    match (&codec, t.kind) {
        (TrackCodec::Video(_), TrackKind::Video) => {
            let mut e = Bytes::new(entry);
            e.skip(24)?;
            t.width = u32::from(e.u16()?);
            t.height = u32::from(e.u16()?);
            e.skip(50)?;
            let mut pasp = None;
            let mut colr_seen = false;
            for child in Boxes::new(e.rest()) {
                let (k, d) = child?;
                match &k {
                    b"av1C" if codec == TrackCodec::Video(VideoCodec::Av1) => {
                        t.codec_private = d.to_vec();
                    }
                    b"avcC" if codec == TrackCodec::Video(VideoCodec::H264) => {
                        // Checked here so a broken record fails the load.
                        super::avc::NalConfig::parse_avcc(d)?;
                        t.codec_private = d.to_vec();
                    }
                    b"hvcC" if codec == TrackCodec::Video(VideoCodec::Hevc) => {
                        super::avc::NalConfig::parse_hvcc(d)?;
                        t.codec_private = d.to_vec();
                    }
                    b"vpcC"
                        if matches!(
                            codec,
                            TrackCodec::Video(VideoCodec::Vp8 | VideoCodec::Vp9)
                        ) =>
                    {
                        t.codec_private = d.to_vec();
                        if !colr_seen {
                            parse_vpcc_color(d, t)?;
                        }
                    }
                    // `colr` takes precedence over `vpcC`'s fields.
                    b"colr" => {
                        parse_colr(d, t)?;
                        colr_seen = true;
                    }
                    b"pasp" => {
                        let mut p = Bytes::new(d);
                        pasp = Some((p.u32()?, p.u32()?));
                    }
                    _ => {}
                }
            }
            if let Some((h, v)) = pasp.filter(|&(h, v)| h > 0 && v > 0 && h != v) {
                let w = u64::from(t.width) * u64::from(h) / u64::from(v);
                t.display_width = u32::try_from(w).unwrap_or(0);
                t.display_height = t.height;
            } else if t.display_width == 0 || t.display_height == 0 {
                (t.display_width, t.display_height) = (t.width, t.height);
            }
            t.codec = codec;
        }
        (TrackCodec::Opus, TrackKind::Audio) => {
            let mut e = Bytes::new(entry);
            e.skip(8)?;
            let version = e.u16()?;
            // Revision, vendor, channel count (dOps has the real one),
            // sample size, pre-defined, reserved.
            e.skip(14)?;
            let rate = e.u32()? >> 16;
            // QuickTime sound sample description versions 1 and 2.
            e.skip(match version {
                1 => 16,
                2 => 36,
                _ => 0,
            })?;
            let dops = find(e.rest(), b"dOps")?.ok_or_else(|| corrupt("Opus without dOps"))?;
            t.codec_private = dops_to_opus_head(dops)?;
            t.channels = u32::from(t.codec_private[9]);
            t.sample_rate = if rate > 0 { rate } else { 48_000 };
            t.codec = codec;
        }
        (TrackCodec::Aac, TrackKind::Audio) => parse_mp4a(entry, t)?,
        (TrackCodec::Unsupported(_), _) => t.codec = codec,
        _ => {
            t.codec =
                TrackCodec::Unsupported(format!("{} in a track of another type", fourcc(&kind)))
        }
    }
    Ok(())
}

/// An `mp4a` sample entry: AAC (or MP3) from its `esds`, which may sit in
/// a QuickTime `wave` box.
fn parse_mp4a(entry: &[u8], t: &mut TrackInfo) -> Result<(), DemuxError> {
    let mut e = Bytes::new(entry);
    e.skip(8)?;
    let version = e.u16()?;
    e.skip(6)?; // revision, vendor
    let channels = u32::from(e.u16()?);
    e.skip(6)?; // sample size, compression id, packet size
    let rate = e.u32()? >> 16;
    e.skip(match version {
        1 => 16,
        2 => 36,
        _ => 0,
    })?;
    let esds = match find(e.rest(), b"esds")? {
        Some(d) => Some(d),
        None => match find(e.rest(), b"wave")? {
            Some(wave) => find(wave, b"esds")?,
            None => None,
        },
    };
    let Some(esds) = esds else {
        t.codec = TrackCodec::Unsupported("mp4a without esds".into());
        return Ok(());
    };
    t.sample_rate = rate;
    t.channels = channels;
    match super::aac::parse_esds(esds)? {
        super::aac::EsdsCodec::Aac(asc) => {
            let config = super::aac::AudioSpecificConfig::parse(&asc)?;
            t.sample_rate = config.output_rate;
            if let Some(c) = config.channels() {
                t.channels = c;
            }
            t.codec_private = asc;
            t.codec = TrackCodec::Aac;
        }
        super::aac::EsdsCodec::Mp3 => t.codec = TrackCodec::Mp3,
        super::aac::EsdsCodec::Other(oti) => {
            t.codec = TrackCodec::Unsupported(format!("mp4a.{oti:02X}"));
        }
    }
    Ok(())
}

/// Raw sample-table boxes of an `stbl`.
#[derive(Debug, Default, Clone, Copy)]
struct Tables<'a> {
    stts: Option<&'a [u8]>,
    ctts: Option<&'a [u8]>,
    stsc: Option<&'a [u8]>,
    stsz: Option<&'a [u8]>,
    stz2: Option<&'a [u8]>,
    stco: Option<&'a [u8]>,
    co64: Option<&'a [u8]>,
    stss: Option<&'a [u8]>,
}

/// Sample sizes: constant or a table of 4/8/16-bit (`stz2`) or 32-bit
/// entries.
enum Sizes<'a> {
    Constant(u32, usize),
    Table {
        data: &'a [u8],
        bits: u8,
        count: usize,
    },
}

impl Sizes<'_> {
    fn count(&self) -> usize {
        match *self {
            Sizes::Constant(_, n) | Sizes::Table { count: n, .. } => n,
        }
    }

    fn get(&self, i: usize) -> u32 {
        match *self {
            Sizes::Constant(s, _) => s,
            Sizes::Table { data, bits, .. } => match bits {
                4 => {
                    let b = data[i / 2];
                    u32::from(if i.is_multiple_of(2) { b >> 4 } else { b & 15 })
                }
                8 => u32::from(data[i]),
                16 => u32::from(u16::from_be_bytes([data[2 * i], data[2 * i + 1]])),
                _ => u32::from_be_bytes([
                    data[4 * i],
                    data[4 * i + 1],
                    data[4 * i + 2],
                    data[4 * i + 3],
                ]),
            },
        }
    }
}

fn parse_sizes<'a>(t: &Tables<'a>) -> Result<Sizes<'a>, DemuxError> {
    if let Some(d) = t.stsz {
        let mut b = Bytes::new(d);
        b.version()?;
        let size = b.u32()?;
        if size != 0 {
            let n = b.u32()? as usize;
            return Ok(Sizes::Constant(size, n));
        }
        let count = b.count(4)?;
        return Ok(Sizes::Table {
            data: b.rest(),
            bits: 32,
            count,
        });
    }
    if let Some(d) = t.stz2 {
        let mut b = Bytes::new(d);
        b.version()?;
        b.skip(3)?;
        let bits = b.u8()?;
        if !matches!(bits, 4 | 8 | 16) {
            return Err(corrupt("invalid stz2 field size"));
        }
        let count = b.u32()? as usize;
        let need = count.checked_mul(usize::from(bits)).map(|b| b.div_ceil(8));
        if need.is_none_or(|n| n > b.rest().len()) {
            return Err(corrupt("table larger than its box"));
        }
        return Ok(Sizes::Table {
            data: b.rest(),
            bits,
            count,
        });
    }
    Err(corrupt("no sample size table"))
}

/// Expands a track's sample tables. `budget` is how many samples the
/// file may still have.
fn build_samples(
    t: &Tables<'_>,
    budget: usize,
) -> Result<(Vec<Sample>, Option<Vec<u32>>), DemuxError> {
    let sizes = parse_sizes(t)?;
    let count = sizes.count();
    if count > MAX_SAMPLES || count > budget {
        return Err(DemuxError::Unsupported("too many samples".into()));
    }
    // Chunk offsets.
    let chunks: Vec<u64> = if let Some(d) = t.stco {
        let mut b = Bytes::new(d);
        b.version()?;
        let n = b.count(4)?;
        (0..n)
            .map(|_| b.u32().map(u64::from))
            .collect::<Result<_, _>>()?
    } else if let Some(d) = t.co64 {
        let mut b = Bytes::new(d);
        b.version()?;
        let n = b.count(8)?;
        (0..n).map(|_| b.u64()).collect::<Result<_, _>>()?
    } else if count == 0 {
        Vec::new()
    } else {
        return Err(corrupt("no chunk offset table"));
    };
    // Sample-to-chunk runs: (first chunk, samples per chunk).
    let stsc: Vec<(u32, u32)> = match t.stsc {
        Some(d) => {
            let mut b = Bytes::new(d);
            b.version()?;
            let n = b.count(12)?;
            (0..n)
                .map(|_| {
                    let (first, per) = (b.u32()?, b.u32()?);
                    b.skip(4)?;
                    Ok((first, per))
                })
                .collect::<Result<_, DemuxError>>()?
        }
        None if count == 0 => Vec::new(),
        None => return Err(corrupt("no sample-to-chunk table")),
    };
    // Samples grow as the tables actually describe them, never from a bare
    // count (a constant-size `stsz` has no per-sample bytes).
    let mut samples: Vec<Sample> = Vec::new();
    let mut run = 0usize;
    'chunks: for (ci, &chunk_offset) in chunks.iter().enumerate() {
        let chunk = u32::try_from(ci + 1).map_err(|_| corrupt("too many chunks"))?;
        while stsc.get(run + 1).is_some_and(|&(first, _)| first <= chunk) {
            run += 1;
        }
        let per = match stsc.get(run) {
            Some(&(first, per)) if first <= chunk => per,
            _ => 0,
        };
        let mut offset = chunk_offset;
        for _ in 0..per {
            if samples.len() == count {
                break 'chunks;
            }
            let size = sizes.get(samples.len());
            samples.push(Sample {
                offset,
                dts: 0,
                size,
                cts_offset: 0,
            });
            offset = offset
                .checked_add(u64::from(size))
                .ok_or_else(|| corrupt("sample offset overflows"))?;
        }
    }
    // Decode times. Samples past the table's end keep the last delta.
    if let Some(d) = t.stts {
        let mut b = Bytes::new(d);
        b.version()?;
        let n = b.count(8)?;
        let (mut i, mut dts, mut delta) = (0usize, 0i64, 0i64);
        for _ in 0..n {
            let c = b.u32()?;
            delta = i64::from(b.u32()?);
            for _ in 0..c {
                let Some(s) = samples.get_mut(i) else { break };
                s.dts = dts;
                dts = dts
                    .checked_add(delta)
                    .ok_or_else(|| corrupt("decode time overflows"))?;
                i += 1;
            }
        }
        for s in samples.iter_mut().skip(i) {
            s.dts = dts;
            dts = dts
                .checked_add(delta)
                .ok_or_else(|| corrupt("decode time overflows"))?;
        }
    } else if !samples.is_empty() {
        return Err(corrupt("no time-to-sample table"));
    }
    // Composition offsets (version 0 is unsigned on paper, but writers put
    // negative values there too: read both as signed).
    if let Some(d) = t.ctts {
        let mut b = Bytes::new(d);
        b.version()?;
        let n = b.count(8)?;
        let mut i = 0usize;
        'ctts: for _ in 0..n {
            let c = b.u32()?;
            let off = b.u32()? as i32;
            for _ in 0..c {
                let Some(s) = samples.get_mut(i) else {
                    break 'ctts;
                };
                s.cts_offset = off;
                i += 1;
            }
        }
    }
    let sync = match t.stss {
        Some(d) => {
            let mut b = Bytes::new(d);
            b.version()?;
            let n = b.count(4)?;
            let mut s: Vec<u32> = (0..n)
                .map(|_| b.u32())
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|&n| n >= 1 && n as usize <= samples.len())
                .collect();
            s.sort_unstable();
            s.dedup();
            Some(s)
        }
        None => None,
    };
    Ok((samples, sync))
}

/// `elst`: the media time shown first and the leading empty edit (in
/// movie ticks). Only the initial edit is applied.
fn parse_elst(data: &[u8]) -> Result<(i64, u64), DemuxError> {
    let mut b = Bytes::new(data);
    let v1 = b.version()? == 1;
    let n = b.count(if v1 { 20 } else { 12 })?;
    let mut empty = 0u64;
    for _ in 0..n {
        let (duration, media_time) = if v1 {
            (b.u64()?, b.u64()? as i64)
        } else {
            (u64::from(b.u32()?), i64::from(b.u32()? as i32))
        };
        b.skip(4)?;
        if media_time == -1 {
            empty = empty.saturating_add(duration);
            continue;
        }
        return Ok((media_time.max(0), empty));
    }
    Ok((0, empty))
}

/// One `trak`; `None` for tracks without the boxes we need or with ID 0.
fn parse_trak(
    data: &[u8],
    movie_timescale: u32,
    budget: usize,
) -> Result<Option<Mp4Track>, DemuxError> {
    let mut info = TrackInfo::default();
    let (mut tkhd_size, mut enabled) = ((0u32, 0u32), true);
    let mut edit = (0i64, 0u64);
    let mut mdia = None;
    for child in Boxes::new(data) {
        let (kind, d) = child?;
        match &kind {
            b"tkhd" => {
                let mut b = Bytes::new(d);
                let version = b.u8()?;
                let flags = b.take(3)?;
                enabled = flags[2] & 1 != 0;
                b.skip(if version == 1 { 16 } else { 8 })?;
                info.id = u64::from(b.u32()?);
                b.skip(if version == 1 { 12 } else { 8 })?;
                b.skip(52)?;
                tkhd_size = (b.u32()? >> 16, b.u32()? >> 16);
            }
            b"edts" => {
                if let Some(elst) = find(d, b"elst")? {
                    edit = parse_elst(elst)?;
                }
            }
            b"mdia" => mdia = Some(d),
            _ => {}
        }
    }
    let Some(mdia) = mdia else { return Ok(None) };
    if info.id == 0 {
        return Ok(None);
    }
    let (Some(mdhd), Some(hdlr)) = (find(mdia, b"mdhd")?, find(mdia, b"hdlr")?) else {
        return Ok(None);
    };
    let (timescale, duration) = parse_time_box(mdhd)?;
    if timescale == 0 {
        return Err(corrupt("zero media timescale"));
    }
    let handler = Bytes::new(hdlr).take(12)?;
    info.kind = match &handler[8..12] {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        _ => TrackKind::Other,
    };
    info.default = enabled;
    info.codec =
        TrackCodec::Unsupported(fourcc(&[handler[8], handler[9], handler[10], handler[11]]));
    let stbl = match find(mdia, b"minf")? {
        Some(minf) => find(minf, b"stbl")?,
        None => None,
    };
    let Some(stbl) = stbl else { return Ok(None) };
    let mut tables = Tables::default();
    let mut stsd = None;
    for child in Boxes::new(stbl) {
        let (kind, d) = child?;
        match &kind {
            b"stsd" => stsd = Some(d),
            b"stts" => tables.stts = Some(d),
            b"ctts" => tables.ctts = Some(d),
            b"stsc" => tables.stsc = Some(d),
            b"stsz" => tables.stsz = Some(d),
            b"stz2" => tables.stz2 = Some(d),
            b"stco" => tables.stco = Some(d),
            b"co64" => tables.co64 = Some(d),
            b"stss" => tables.stss = Some(d),
            _ => {}
        }
    }
    if info.kind == TrackKind::Video {
        // tkhd's size is the display size; the sample entry has the coded.
        (info.display_width, info.display_height) = tkhd_size;
    }
    if let Some(stsd) = stsd {
        parse_stsd(stsd, &mut info)?;
    }
    let (samples, sync) = build_samples(&tables, budget)?;
    let (media_time, empty) = edit;
    let empty_edit_us = i64::try_from(empty)
        .map(|e| scale(e, 1_000_000, u64::from(movie_timescale)))
        .unwrap_or(0);
    Ok(Some(Mp4Track {
        info,
        timescale,
        duration,
        samples,
        sync,
        media_time,
        empty_edit_us,
    }))
}

/// Parses a `moov` payload. Tracks keep their `tkhd` enabled flag in
/// [`TrackInfo::default`] until the driver picks one default per kind.
pub fn parse_moov(data: &[u8]) -> Result<Movie, DemuxError> {
    let mut movie = Movie {
        timescale: 0,
        duration_us: None,
        tracks: Vec::new(),
        fragmented: false,
    };
    let mut duration = None;
    let mut budget = MAX_TOTAL_SAMPLES;
    for child in Boxes::new(data) {
        let (kind, d) = child?;
        match &kind {
            b"mvhd" => (movie.timescale, duration) = parse_time_box(d)?,
            b"mvex" => movie.fragmented = true,
            b"trak" if movie.tracks.len() < MAX_TRACKS => {
                if let Some(t) = parse_trak(d, movie.timescale, budget)?
                    && !movie.tracks.iter().any(|o| o.info.id == t.info.id)
                {
                    budget -= t.samples.len();
                    movie.tracks.push(t);
                }
            }
            // M3: `mvex`/`trex` defaults are read here for fragments.
            _ => {}
        }
    }
    movie.duration_us = duration
        .and_then(|d| i64::try_from(d).ok())
        .filter(|_| movie.timescale > 0)
        .map(|d| scale(d, 1_000_000, u64::from(movie.timescale)))
        .or_else(|| {
            movie
                .tracks
                .iter()
                .filter_map(|t| {
                    let d = i64::try_from(t.duration?).ok()?;
                    Some(scale(d, 1_000_000, u64::from(t.timescale)))
                })
                .max()
        });
    Ok(movie)
}

// ---------------------------------------------------------------------------
// File driver.

/// The MP4 file demuxer (non-fragmented files).
pub struct Mp4Demuxer {
    input: Input<Box<dyn ReadSeek>>,
    movie: Movie,
    infos: Vec<TrackInfo>,
    /// Next sample per track (`samples.len()` when done or not playable).
    cursors: Vec<usize>,
    ended: bool,
}

impl std::fmt::Debug for Mp4Demuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mp4Demuxer")
            .field("tracks", &self.infos)
            .field("duration_us", &self.movie.duration_us)
            .field("cursors", &self.cursors)
            .finish_non_exhaustive()
    }
}

impl Mp4Demuxer {
    /// Finds and parses `moov`.
    pub fn open(source: Box<dyn ReadSeek>) -> Result<Self, DemuxError> {
        let mut input = Input::new(source);
        let io_err = |e: io::Error| header_io_error(&e);
        let mut pos = 0u64;
        let mut moov = None;
        for _ in 0..MAX_TOP_LEVEL_BOXES {
            let mut buf = [0u8; 32];
            let n = input.read_at(pos, &mut buf).map_err(io_err)?;
            let Some(h) = box_header(&buf[..n])? else {
                break;
            };
            if &h.kind == b"moov" {
                let size = match h.size {
                    Some(s) => s,
                    None => input.len().map_err(io_err)?.saturating_sub(pos),
                };
                let payload = size - h.header_len as u64;
                if payload > MAX_HEADER_BYTES {
                    return Err(corrupt("moov too large"));
                }
                let data = input
                    .read_vec_at(pos + h.header_len as u64, payload as usize)
                    .map_err(io_err)?;
                moov = Some(parse_moov(&data)?);
                break;
            }
            let Some(size) = h.size else { break };
            pos = pos
                .checked_add(size)
                .ok_or_else(|| corrupt("box offset overflows"))?;
        }
        let Some(mut movie) = moov else {
            return Err(DemuxError::Unsupported("truncated (no moov box)".into()));
        };
        if movie.tracks.is_empty() {
            return Err(DemuxError::Unsupported("no tracks".into()));
        }
        if movie.fragmented && movie.tracks.iter().all(|t| t.samples.is_empty()) {
            return Err(DemuxError::Unsupported("fragmented MP4".into()));
        }
        // MP4 has no default flag: the first enabled track of each kind.
        let mut kinds = Vec::new();
        for t in &mut movie.tracks {
            let first = t.info.default && !kinds.contains(&t.info.kind);
            if first {
                kinds.push(t.info.kind);
            }
            t.info.default = first;
        }
        let infos = movie.tracks.iter().map(|t| t.info.clone()).collect();
        let cursors = movie
            .tracks
            .iter()
            .map(|t| {
                if t.info.codec.supported() {
                    0
                } else {
                    t.samples.len()
                }
            })
            .collect();
        Ok(Mp4Demuxer {
            input,
            movie,
            infos,
            cursors,
            ended: false,
        })
    }

    /// The track whose next sample comes first in the file.
    fn next_track(&self) -> Option<usize> {
        self.movie
            .tracks
            .iter()
            .zip(&self.cursors)
            .enumerate()
            .filter_map(|(i, (t, &c))| t.samples.get(c).map(|s| (s.offset, i)))
            .min()
            .map(|(_, i)| i)
    }
}

impl Demuxer for Mp4Demuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.infos
    }

    fn duration_us(&self) -> Option<i64> {
        self.movie.duration_us
    }

    fn next_packet(&mut self) -> Result<Option<Packet>, DemuxError> {
        if self.ended {
            return Ok(None);
        }
        let Some(ti) = self.next_track() else {
            self.ended = true;
            return Ok(None);
        };
        let track = &self.movie.tracks[ti];
        let i = self.cursors[ti];
        let s = track.samples[i];
        if s.size as usize > MAX_PACKET_BYTES {
            self.cursors[ti] += 1;
            return Err(corrupt("sample too large"));
        }
        let data = match self.input.read_vec_at(s.offset, s.size as usize) {
            Ok(d) => d,
            Err(e) => {
                stream_io_error(&e)?;
                self.ended = true;
                return Ok(None);
            }
        };
        self.cursors[ti] += 1;
        let track = &self.movie.tracks[ti];
        Ok(Some(Packet {
            track: track.info.id,
            pts_us: track.pts_us(i),
            duration_us: track.duration_us(i),
            keyframe: track.is_sync(i),
            data,
            discard_padding_us: 0,
            config: None,
        }))
    }

    fn seek(&mut self, target_us: i64) -> Result<i64, DemuxError> {
        let playable = |t: &Mp4Track| t.info.codec.supported() && !t.samples.is_empty();
        let tracks = &self.movie.tracks;
        let Some(reference) = tracks
            .iter()
            .position(|t| playable(t) && t.info.kind == TrackKind::Video)
            .or_else(|| tracks.iter().position(playable))
        else {
            self.ended = true;
            return Ok(0);
        };
        let r = &tracks[reference];
        let Some(key) = r.sync_at_or_before(target_us).or_else(|| r.first_sync()) else {
            self.ended = true;
            return Ok(0);
        };
        let key_us = r.pts_us(key);
        for (i, t) in tracks.iter().enumerate() {
            self.cursors[i] = if !playable(t) {
                t.samples.len()
            } else if i == reference {
                key
            } else {
                t.sync_at_or_before(key_us).unwrap_or(0)
            };
        }
        self.ended = false;
        Ok(key_us)
    }
}

#[cfg(test)]
mod tests;
