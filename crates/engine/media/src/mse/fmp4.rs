//! The ISO BMFF byte stream format for MSE
//! (<https://w3c.github.io/mse-byte-stream-format-isobmff/>): an
//! initialization segment is `ftyp` + `moov` (with `mvex`); a media
//! segment is (`styp`) `moof` + `mdat`. `sidx`, `emsg`, `prft`, `free`,
//! `skip` and unknown boxes are skipped without being buffered.
//!
//! `moof` is buffered whole (bounded) and expanded into a sample list:
//! `tfhd` defaults over `trex` defaults, `tfdt` (or the end of the track's
//! previous fragment), any number of `trun`s and `traf`s, data offsets from
//! the `moof` (`default-base-is-moof`, or the ISO rules without it). The
//! `mdat` is not buffered whole: each sample is emitted as soon as its bytes
//! are in, so a segment appended in pieces plays as it arrives.

use std::collections::VecDeque;

use super::stream::{ByteStream, InitSegment, Pending, RawFrame, StreamEvent};
use crate::demux::mp4::{Boxes, Bytes, box_header, find, parse_moov};
use crate::demux::{
    Container, DemuxError, MAX_HEADER_BYTES, MAX_PACKET_BYTES, TrackKind, corrupt, scale,
};

/// Largest `moof`.
const MAX_MOOF: u64 = 32 << 20;
/// Most samples of one `moof`.
const MAX_FRAGMENT_SAMPLES: usize = 1 << 20;

/// `trex` defaults.
#[derive(Debug, Clone, Copy, Default)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Debug, Clone)]
struct Track {
    id: u32,
    timescale: u32,
    media_time: i64,
    empty_edit_us: i64,
    audio: bool,
    trex: Defaults,
    /// Decode time (ticks) after the last fragment's samples.
    next_dts: Option<i64>,
}

/// A sample of the current fragment whose bytes are (or will be) in the
/// `mdat`.
#[derive(Debug, Clone, Copy)]
struct Sample {
    /// Stream offset of its first byte.
    offset: u64,
    size: u32,
    track: u32,
    pts: i64,
    dts: i64,
    duration: i64,
    keyframe: bool,
}

/// The fragmented MP4 byte-stream parser.
#[derive(Debug, Default)]
pub(crate) struct Fmp4Stream {
    input: Pending,
    skip: u64,
    tracks: Vec<Track>,
    have_init: bool,
    samples: VecDeque<Sample>,
    /// Inside an `mdat` ending at this stream offset.
    mdat_end: Option<u64>,
    /// A `moof` was parsed and its `mdat` not finished.
    in_segment: bool,
}

/// A FullBox header: (version, flags).
fn full_box(b: &mut Bytes<'_>) -> Result<(u8, u32), DemuxError> {
    let v = b.u32()?;
    Ok(((v >> 24) as u8, v & 0x00FF_FFFF))
}

impl Fmp4Stream {
    pub(crate) fn new() -> Fmp4Stream {
        Fmp4Stream::default()
    }

    fn init(&mut self, moov: &[u8], out: &mut Vec<StreamEvent>) -> Result<(), DemuxError> {
        let movie = parse_moov(moov)?;
        let mut trex = Vec::new();
        if let Some(mvex) = find(moov, b"mvex")? {
            for child in Boxes::new(mvex) {
                let (kind, d) = child?;
                if &kind == b"trex" {
                    let mut b = Bytes::new(d);
                    full_box(&mut b)?;
                    let id = b.u32()?;
                    let _description = b.u32()?;
                    trex.push((
                        id,
                        Defaults {
                            duration: b.u32()?,
                            size: b.u32()?,
                            flags: b.u32()?,
                        },
                    ));
                }
            }
        }
        self.tracks = movie
            .tracks
            .iter()
            .filter_map(|t| {
                let id = u32::try_from(t.info.id).ok()?;
                Some(Track {
                    id,
                    timescale: t.timescale,
                    media_time: t.media_time,
                    empty_edit_us: t.empty_edit_us,
                    audio: t.info.kind == TrackKind::Audio,
                    trex: trex
                        .iter()
                        .find(|(i, _)| *i == id)
                        .map(|(_, d)| *d)
                        .unwrap_or_default(),
                    next_dts: None,
                })
            })
            .collect();
        self.have_init = true;
        self.samples.clear();
        let mut infos: Vec<_> = movie.tracks.into_iter().map(|t| t.info).collect();
        // MP4 has no default flag: the first enabled track of each kind.
        let mut kinds = Vec::new();
        for t in &mut infos {
            let first = t.default && !kinds.contains(&t.kind);
            if first {
                kinds.push(t.kind);
            }
            t.default = first;
        }
        out.push(StreamEvent::Init(InitSegment {
            tracks: infos,
            duration_us: movie.duration_us.filter(|&d| d > 0),
            container: Container::Mp4,
        }));
        Ok(())
    }

    /// Expands a `moof` that starts at stream offset `moof_start`.
    fn moof(&mut self, moof: &[u8], moof_start: u64) -> Result<(), DemuxError> {
        if !self.have_init {
            return Err(corrupt("media segment before an initialization segment"));
        }
        let mut samples = Vec::new();
        // Without default-base-is-moof, a traf's data starts where the
        // previous traf's ended.
        let mut prev_traf_end = moof_start;
        for child in Boxes::new(moof) {
            let (kind, traf) = child?;
            if &kind != b"traf" {
                continue;
            }
            let tfhd = find(traf, b"tfhd")?.ok_or_else(|| corrupt("traf without tfhd"))?;
            let mut b = Bytes::new(tfhd);
            let (_, flags) = full_box(&mut b)?;
            let id = b.u32()?;
            let Some(ti) = self.tracks.iter().position(|t| t.id == id) else {
                // A track the initialization segment did not list.
                continue;
            };
            let trex = self.tracks[ti].trex;
            let base = if flags & 0x1 != 0 {
                b.u64()?
            } else if flags & 0x2_0000 != 0 {
                moof_start
            } else {
                prev_traf_end
            };
            if flags & 0x2 != 0 {
                b.u32()?; // sample description index
            }
            let d_duration = if flags & 0x8 != 0 {
                b.u32()?
            } else {
                trex.duration
            };
            let d_size = if flags & 0x10 != 0 {
                b.u32()?
            } else {
                trex.size
            };
            let d_flags = if flags & 0x20 != 0 {
                b.u32()?
            } else {
                trex.flags
            };
            if flags & 0x1_0000 != 0 {
                // duration-is-empty: no samples.
                continue;
            }
            let mut dts = match find(traf, b"tfdt")? {
                Some(tfdt) => {
                    let mut b = Bytes::new(tfdt);
                    let (version, _) = full_box(&mut b)?;
                    let t = if version == 1 {
                        b.u64()?
                    } else {
                        u64::from(b.u32()?)
                    };
                    i64::try_from(t).map_err(|_| corrupt("decode time overflows"))?
                }
                None => self.tracks[ti].next_dts.unwrap_or(0),
            };
            let mut data_pos = base;
            let mut first_trun = true;
            for child in Boxes::new(traf) {
                let (kind, trun) = child?;
                if &kind != b"trun" {
                    continue;
                }
                let mut b = Bytes::new(trun);
                let (version, tflags) = full_box(&mut b)?;
                let per = [0x100, 0x200, 0x400, 0x800]
                    .iter()
                    .filter(|&&f| tflags & f != 0)
                    .count()
                    * 4;
                let count = b.u32()? as usize;
                if let Some(total) = samples.len().checked_add(count)
                    && total > MAX_FRAGMENT_SAMPLES
                {
                    return Err(corrupt("too many samples in a fragment"));
                }
                if tflags & 0x1 != 0 {
                    let off = b.u32()? as i32;
                    data_pos = base
                        .checked_add_signed(i64::from(off))
                        .ok_or_else(|| corrupt("data offset out of range"))?;
                } else if first_trun {
                    data_pos = base;
                }
                first_trun = false;
                let first_flags = if tflags & 0x4 != 0 {
                    Some(b.u32()?)
                } else {
                    None
                };
                if count
                    .checked_mul(per)
                    .is_none_or(|need| need > b.rest().len())
                {
                    return Err(corrupt("trun larger than its box"));
                }
                let t = &self.tracks[ti];
                for i in 0..count {
                    let duration = if tflags & 0x100 != 0 {
                        b.u32()?
                    } else {
                        d_duration
                    };
                    let size = if tflags & 0x200 != 0 {
                        b.u32()?
                    } else {
                        d_size
                    };
                    let sflags = if tflags & 0x400 != 0 {
                        b.u32()?
                    } else if i == 0 {
                        first_flags.unwrap_or(d_flags)
                    } else {
                        d_flags
                    };
                    let cts = if tflags & 0x800 != 0 {
                        let v = b.u32()?;
                        if version == 0 {
                            i64::from(v)
                        } else {
                            i64::from(v as i32)
                        }
                    } else {
                        0
                    };
                    if size as usize > MAX_PACKET_BYTES {
                        return Err(corrupt("sample too large"));
                    }
                    let to_us = |ticks: i64| {
                        scale(
                            ticks.saturating_sub(t.media_time),
                            1_000_000,
                            u64::from(t.timescale),
                        )
                        .saturating_add(t.empty_edit_us)
                    };
                    if size > 0 {
                        samples.push(Sample {
                            offset: data_pos,
                            size,
                            track: id,
                            pts: to_us(dts.saturating_add(cts)),
                            dts: to_us(dts),
                            duration: scale(i64::from(duration), 1_000_000, u64::from(t.timescale)),
                            keyframe: t.audio || sflags & 0x1_0000 == 0,
                        });
                    }
                    data_pos = data_pos
                        .checked_add(u64::from(size))
                        .ok_or_else(|| corrupt("sample offset overflows"))?;
                    dts = dts.saturating_add(i64::from(duration));
                }
            }
            prev_traf_end = data_pos;
            self.tracks[ti].next_dts = Some(dts);
        }
        samples.sort_by_key(|s| s.offset);
        if samples.first().is_some_and(|s| s.offset < moof_start) {
            return Err(corrupt("sample data before its moof"));
        }
        self.samples.extend(samples);
        self.in_segment = true;
        Ok(())
    }

    /// Emits the samples whose bytes are in; `Ok(false)` when more bytes
    /// are needed.
    fn mdat(&mut self, end: u64, out: &mut Vec<StreamEvent>) -> Result<bool, DemuxError> {
        loop {
            let at = self.input.offset;
            let have = at + self.input.len() as u64;
            match self.samples.front().copied() {
                Some(s) if s.offset < end => {
                    if s.offset < at {
                        return Err(corrupt("overlapping samples"));
                    }
                    let s_end = s.offset + u64::from(s.size);
                    if s_end > end {
                        return Err(corrupt("sample outside its mdat"));
                    }
                    if s_end > have {
                        // Skip what comes before the sample, wait for it.
                        self.input.consume((s.offset - at) as usize);
                        return Ok(false);
                    }
                    let from = (s.offset - at) as usize;
                    let data = self.input.data()[from..from + s.size as usize].to_vec();
                    self.input.consume(from + s.size as usize);
                    self.samples.pop_front();
                    out.push(StreamEvent::Frame(RawFrame {
                        track: u64::from(s.track),
                        pts: s.pts,
                        dts: s.dts,
                        duration: s.duration.max(1),
                        keyframe: s.keyframe,
                        data,
                        discard_padding: 0,
                    }));
                }
                _ => {
                    // Nothing more in this mdat: skip to its end.
                    let rest = end - at;
                    if rest > self.input.len() as u64 {
                        let n = self.input.len();
                        self.input.consume(n);
                        self.skip = rest - n as u64;
                        self.mdat_end = None;
                        self.finish_segment();
                        return Ok(false);
                    }
                    self.input.consume(rest as usize);
                    self.mdat_end = None;
                    self.finish_segment();
                    return Ok(true);
                }
            }
        }
    }

    fn finish_segment(&mut self) {
        if self.samples.is_empty() {
            self.in_segment = false;
        }
    }

    fn step(&mut self, out: &mut Vec<StreamEvent>) -> Result<bool, DemuxError> {
        if self.skip > 0 {
            let n = self.skip.min(self.input.len() as u64) as usize;
            self.input.consume(n);
            self.skip -= n as u64;
            if self.skip > 0 {
                return Ok(false);
            }
        }
        if let Some(end) = self.mdat_end {
            return self.mdat(end, out);
        }
        let Some(h) = box_header(self.input.data())? else {
            return Ok(false);
        };
        let start = self.input.offset;
        let whole = |max: u64, input: &Pending| -> Result<Option<usize>, DemuxError> {
            let size = h.size.ok_or_else(|| corrupt("box without a size"))?;
            if size - h.header_len as u64 > max {
                return Err(corrupt("box too large"));
            }
            Ok((input.len() as u64 >= size).then_some(size as usize))
        };
        match &h.kind {
            b"moov" => {
                let Some(total) = whole(MAX_HEADER_BYTES, &self.input)? else {
                    return Ok(false);
                };
                let data = self.input.data()[h.header_len..total].to_vec();
                self.input.consume(total);
                self.init(&data, out)?;
            }
            b"moof" => {
                let Some(total) = whole(MAX_MOOF, &self.input)? else {
                    return Ok(false);
                };
                let data = self.input.data()[h.header_len..total].to_vec();
                self.input.consume(total);
                self.moof(&data, start)?;
            }
            b"mdat" => {
                let size = h.size.ok_or_else(|| corrupt("mdat without a size"))?;
                if !self.have_init {
                    return Err(corrupt("media data before an initialization segment"));
                }
                self.input.consume(h.header_len);
                self.mdat_end = Some(start + size);
            }
            _ => {
                let size = h.size.ok_or_else(|| corrupt("box without a size"))?;
                self.input.consume(h.header_len);
                self.skip = size - h.header_len as u64;
            }
        }
        Ok(true)
    }
}

impl ByteStream for Fmp4Stream {
    fn push(&mut self, data: &[u8], out: &mut Vec<StreamEvent>) -> Result<(), DemuxError> {
        self.input.push(data)?;
        let mut guard = 0usize;
        while self.step(out)? {
            guard += 1;
            if guard > 1 << 26 {
                return Err(corrupt("parser made no progress"));
            }
        }
        Ok(())
    }

    fn reset(&mut self, _out: &mut Vec<StreamEvent>) {
        self.input.clear();
        self.skip = 0;
        self.samples.clear();
        self.mdat_end = None;
        self.in_segment = false;
    }

    fn in_media_segment(&self) -> bool {
        self.in_segment
    }
}
