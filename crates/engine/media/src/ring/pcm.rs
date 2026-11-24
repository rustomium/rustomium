//! The PCM ring: decoded audio from a media process (later also from a
//! renderer's Web Audio graph) to the browser's audio service.
//!
//! Layout (little-endian):
//!
//! | Offset | Field | Written by |
//! |---|---|---|
//! | 0 | magic `PCM1` | browser (creation) |
//! | 4 | layout version | browser |
//! | 8 | channels | browser |
//! | 12 | sample rate (Hz) | browser |
//! | 16 | capacity (frames) | browser |
//! | 24 | frames written so far (`u64`) | producer |
//! | 32 | frames read so far (`u64`) | consumer |
//! | 40 | flags (bit 0: end of stream, bit 1: hold) | producer |
//! | 44 | gain (`f32`, 0–1) | producer |
//! | 48 | discard up to this frame (`u64`) | producer |
//! | 64 | interleaved `f32` samples, `capacity × channels` | producer |
//!
//! The consumer never trusts the ring's geometry: it keeps the layout it
//! created the ring with and its own read position, and only reads the
//! producer's write position, which it bounds (a position more than one
//! ring ahead is an overrun: the consumer skips to the newest data).
//!
//! The producer controls playback without waiting for the ring to drain:
//! **hold** makes the consumer read nothing (a paused player keeps its
//! queued audio for when it resumes), **gain** is applied by the mixer (so
//! `volume` changes are heard at once), and **discard** skips queued
//! frames (a seek). The consumer's read position is the audio clock: the
//! producer maps it back to media time.

use std::io;
use std::sync::atomic::{Ordering, fence};

use rustomium_ipc::os::SharedMemory;
use serde::{Deserialize, Serialize};

use super::{RingError, put_u32, u32_at, u64_at};

/// `PCM1`.
pub const MAGIC: u32 = u32::from_le_bytes(*b"PCM1");
/// The layout version.
pub const VERSION: u32 = 2;
/// Bytes before the samples.
pub const HEADER_SIZE: usize = 64;
/// Most channels a stream may have.
pub const MAX_CHANNELS: u32 = 8;
/// Lowest sample rate accepted.
pub const MIN_RATE: u32 = 3_000;
/// Highest sample rate accepted (Web Audio allows up to 768 kHz; media
/// files do not go above 384 kHz).
pub const MAX_RATE: u32 = 384_000;
/// Largest ring, in frames (about 44 s at 48 kHz).
pub const MAX_CAPACITY: u32 = 1 << 21;

const CHANNELS_AT: usize = 8;
const RATE_AT: usize = 12;
const CAPACITY_AT: usize = 16;
const WRITE_AT: usize = 24;
const READ_AT: usize = 32;
const FLAGS_AT: usize = 40;
const GAIN_AT: usize = 44;
const DISCARD_AT: usize = 48;
const FLAG_END: u32 = 1;
const FLAG_HOLD: u32 = 2;

/// Sample rate and channel count of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PcmFormat {
    /// Frames per second.
    pub sample_rate: u32,
    /// Interleaved channels per frame.
    pub channels: u32,
}

impl PcmFormat {
    /// Checks the ranges above.
    pub fn validate(&self) -> Result<(), RingError> {
        if !(1..=MAX_CHANNELS).contains(&self.channels) {
            return Err(RingError::Field("channels"));
        }
        if !(MIN_RATE..=MAX_RATE).contains(&self.sample_rate) {
            return Err(RingError::Field("sample rate"));
        }
        Ok(())
    }
}

/// The geometry of a PCM ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmLayout {
    /// The stream's format.
    pub format: PcmFormat,
    /// Capacity in frames.
    pub capacity: u32,
}

impl PcmLayout {
    /// A validated layout.
    pub fn new(format: PcmFormat, capacity: u32) -> Result<PcmLayout, RingError> {
        format.validate()?;
        if !(1..=MAX_CAPACITY).contains(&capacity) {
            return Err(RingError::Field("capacity"));
        }
        Ok(PcmLayout { format, capacity })
    }

    /// A layout holding about `seconds` of audio.
    pub fn for_duration(format: PcmFormat, seconds: f64) -> Result<PcmLayout, RingError> {
        let frames = (f64::from(format.sample_rate) * seconds.clamp(0.0, 40.0)).ceil();
        PcmLayout::new(format, (frames as u32).max(1))
    }

    fn frame_bytes(&self) -> usize {
        self.format.channels as usize * 4
    }

    /// Size of the shared memory section.
    pub fn byte_len(&self) -> usize {
        HEADER_SIZE + self.capacity as usize * self.frame_bytes()
    }

    /// Parses and validates a copied-out header of a section of
    /// `section_len` bytes.
    pub fn parse(header: &[u8], section_len: usize) -> Result<PcmLayout, RingError> {
        if header.len() < HEADER_SIZE {
            return Err(RingError::Size);
        }
        if u32_at(header, 0) != MAGIC {
            return Err(RingError::Magic);
        }
        if u32_at(header, 4) != VERSION {
            return Err(RingError::Version);
        }
        let layout = PcmLayout::new(
            PcmFormat {
                channels: u32_at(header, CHANNELS_AT),
                sample_rate: u32_at(header, RATE_AT),
            },
            u32_at(header, CAPACITY_AT),
        )?;
        if layout.byte_len() > section_len {
            return Err(RingError::Size);
        }
        Ok(layout)
    }

    fn header(&self) -> [u8; HEADER_SIZE] {
        let mut h = [0u8; HEADER_SIZE];
        put_u32(&mut h, 0, MAGIC);
        put_u32(&mut h, 4, VERSION);
        put_u32(&mut h, CHANNELS_AT, self.format.channels);
        put_u32(&mut h, RATE_AT, self.format.sample_rate);
        put_u32(&mut h, CAPACITY_AT, self.capacity);
        put_u32(&mut h, GAIN_AT, 1.0f32.to_bits());
        h
    }

    /// Byte offset of frame `index` (any position; wraps).
    fn offset(&self, index: u64) -> usize {
        HEADER_SIZE + (index % u64::from(self.capacity)) as usize * self.frame_bytes()
    }
}

/// Creates a ring (in the browser) and returns its shared memory, to be
/// moved to the producer, and the consumer's reader.
pub fn create(layout: PcmLayout) -> io::Result<(SharedMemory, PcmRingReader)> {
    let shm = SharedMemory::create(layout.byte_len())?;
    shm.write(0, &layout.header())
        .map_err(|e| io::Error::other(e.to_string()))?;
    let reader =
        PcmRingReader::new(shm.clone(), layout).map_err(|e| io::Error::other(e.to_string()))?;
    Ok((shm, reader))
}

fn read_u64(shm: &SharedMemory, at: usize) -> u64 {
    let mut b = [0u8; 8];
    // Out of bounds cannot happen for a validated layout; read as 0.
    let _ = shm.read_into(at, &mut b);
    u64::from_le_bytes(b)
}

/// The producer's side (media process).
#[derive(Debug)]
pub struct PcmRingWriter {
    shm: SharedMemory,
    layout: PcmLayout,
    written: u64,
    flags: u32,
    bytes: Vec<u8>,
}

impl PcmRingWriter {
    /// Opens a ring created by the browser.
    pub fn open(shm: SharedMemory) -> Result<PcmRingWriter, RingError> {
        let header = shm.read(0, HEADER_SIZE.min(shm.len()))?;
        let layout = PcmLayout::parse(&header, shm.len())?;
        Ok(PcmRingWriter {
            written: u64_at(&header, WRITE_AT),
            flags: u32_at(&header, FLAGS_AT),
            shm,
            layout,
            bytes: Vec::new(),
        })
    }

    /// Frames written so far (the next frame's index).
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Frames the consumer has read so far: the audio clock (frames
    /// handed to the mixer). Never more than [`PcmRingWriter::written`].
    pub fn consumed(&self) -> u64 {
        fence(Ordering::Acquire);
        // A consumer position past ours is impossible; a torn value is
        // clamped.
        read_u64(&self.shm, READ_AT).min(self.written)
    }

    fn set_flag(&mut self, flag: u32, on: bool) {
        if on {
            self.flags |= flag;
        } else {
            self.flags &= !flag;
        }
        fence(Ordering::Release);
        let _ = self.shm.write(FLAGS_AT, &self.flags.to_le_bytes());
    }

    /// Holds (`true`) or releases the stream: while held the consumer
    /// reads nothing and counts no underruns (a paused player).
    pub fn set_hold(&mut self, hold: bool) {
        self.set_flag(FLAG_HOLD, hold);
    }

    /// The gain the mixer applies (`volume`, 0 when muted).
    pub fn set_gain(&mut self, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let _ = self.shm.write(GAIN_AT, &gain.to_bits().to_le_bytes());
    }

    /// Discards every frame written so far that the consumer has not read
    /// yet (a seek); returns the index the next written frame gets.
    pub fn discard_queued(&mut self) -> u64 {
        fence(Ordering::Release);
        let _ = self.shm.write(DISCARD_AT, &self.written.to_le_bytes());
        self.written
    }

    /// The ring's geometry.
    pub fn layout(&self) -> PcmLayout {
        self.layout
    }

    /// Frames that can be written now.
    pub fn space(&self) -> usize {
        let read = read_u64(&self.shm, READ_AT);
        fence(Ordering::Acquire);
        let used = self
            .written
            .wrapping_sub(read)
            .min(u64::from(self.layout.capacity));
        (u64::from(self.layout.capacity) - used) as usize
    }

    /// Writes as many whole frames of `samples` (interleaved) as fit;
    /// returns the number of frames written.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let channels = self.layout.format.channels as usize;
        let frames = (samples.len() / channels).min(self.space());
        if frames == 0 {
            return 0;
        }
        let mut done = 0;
        while done < frames {
            let index = self.written.wrapping_add(done as u64);
            let to_end =
                self.layout.capacity as usize - (index % u64::from(self.layout.capacity)) as usize;
            let n = to_end.min(frames - done);
            self.bytes.clear();
            for s in &samples[done * channels..(done + n) * channels] {
                self.bytes.extend_from_slice(&s.to_le_bytes());
            }
            // In bounds: the layout was validated against the section.
            let _ = self.shm.write(self.layout.offset(index), &self.bytes);
            done += n;
        }
        fence(Ordering::Release);
        self.written = self.written.wrapping_add(frames as u64);
        let _ = self.shm.write(WRITE_AT, &self.written.to_le_bytes());
        frames
    }

    /// Marks the end of the stream (the consumer drains, then reports it).
    pub fn end_of_stream(&mut self) {
        self.set_flag(FLAG_END, true);
    }

    /// Clears the end-of-stream mark (more data follows: a seek or a loop
    /// after the end).
    pub fn resume_stream(&mut self) {
        self.set_flag(FLAG_END, false);
    }
}

/// The consumer's side (audio service). Every value it returns is bounded
/// and finite whatever the producer wrote.
#[derive(Debug)]
pub struct PcmRingReader {
    shm: SharedMemory,
    layout: PcmLayout,
    read: u64,
    overruns: u64,
    bytes: Vec<u8>,
}

impl PcmRingReader {
    /// A reader for a ring created with `layout` (the creator's own copy,
    /// not the header in shared memory).
    pub fn new(shm: SharedMemory, layout: PcmLayout) -> Result<PcmRingReader, RingError> {
        let layout = PcmLayout::new(layout.format, layout.capacity)?;
        if layout.byte_len() > shm.len() {
            return Err(RingError::Size);
        }
        Ok(PcmRingReader {
            shm,
            layout,
            read: 0,
            overruns: 0,
            bytes: Vec::new(),
        })
    }

    /// The ring's geometry.
    pub fn layout(&self) -> PcmLayout {
        self.layout
    }

    /// Times the producer was more than one ring ahead (or reported an
    /// impossible position) and data was skipped.
    pub fn overruns(&self) -> u64 {
        self.overruns
    }

    fn flags(&self) -> u32 {
        let mut b = [0u8; 4];
        let _ = self.shm.read_into(FLAGS_AT, &mut b);
        u32::from_le_bytes(b)
    }

    /// Frames ready to read (0 while the producer holds the stream).
    pub fn available(&mut self) -> usize {
        let written = read_u64(&self.shm, WRITE_AT);
        fence(Ordering::Acquire);
        let capacity = u64::from(self.layout.capacity);
        if written.wrapping_sub(self.read) > capacity {
            // Overrun, or a position going backwards: resynchronize on the
            // newest ring's worth of data.
            self.overruns += 1;
            self.read = written.wrapping_sub(capacity);
        }
        let ahead = written.wrapping_sub(self.read);
        // Frames the producer discarded (a seek) are skipped, within what
        // was written.
        let skip = read_u64(&self.shm, DISCARD_AT).wrapping_sub(self.read);
        if skip > 0 && skip <= ahead {
            self.read = self.read.wrapping_add(skip);
            let _ = self.shm.write(READ_AT, &self.read.to_le_bytes());
        }
        if self.held() {
            return 0;
        }
        written.wrapping_sub(self.read).min(capacity) as usize
    }

    /// Whether the producer holds the stream (paused).
    pub fn held(&self) -> bool {
        self.flags() & FLAG_HOLD != 0
    }

    /// The producer's gain for this stream, 0–1.
    pub fn gain(&self) -> f32 {
        let mut b = [0u8; 4];
        let _ = self.shm.read_into(GAIN_AT, &mut b);
        let g = f32::from_bits(u32::from_le_bytes(b));
        if g.is_finite() {
            g.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Whether the producer marked the end of the stream and everything
    /// was read.
    pub fn ended(&mut self) -> bool {
        self.flags() & FLAG_END != 0 && self.available() == 0
    }

    /// Reads up to `out.len() / channels` frames (interleaved) into `out`;
    /// returns the number of frames read. Samples are finite and within
    /// [-1, 1].
    pub fn read(&mut self, out: &mut [f32]) -> usize {
        let channels = self.layout.format.channels as usize;
        let frames = (out.len() / channels).min(self.available());
        let frame_bytes = channels * 4;
        let mut done = 0;
        while done < frames {
            let index = self.read.wrapping_add(done as u64);
            let to_end =
                self.layout.capacity as usize - (index % u64::from(self.layout.capacity)) as usize;
            let n = to_end.min(frames - done);
            self.bytes.resize(n * frame_bytes, 0);
            // In bounds: the layout was checked against the section.
            let _ = self
                .shm
                .read_into(self.layout.offset(index), &mut self.bytes);
            for (o, b) in out[done * channels..(done + n) * channels]
                .iter_mut()
                .zip(self.bytes.as_chunks::<4>().0)
            {
                *o = scrub(f32::from_le_bytes(*b));
            }
            done += n;
        }
        if frames > 0 {
            // Our copies are done before the producer may reuse the space.
            fence(Ordering::Release);
            self.read = self.read.wrapping_add(frames as u64);
            let _ = self.shm.write(READ_AT, &self.read.to_le_bytes());
        }
        frames
    }
}

/// A finite sample within [-1, 1] (NaN and infinities become silence).
pub fn scrub(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo() -> PcmFormat {
        PcmFormat {
            sample_rate: 48_000,
            channels: 2,
        }
    }

    #[test]
    fn samples_round_trip_across_the_wrap() {
        let layout = PcmLayout::new(stereo(), 5).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        let mut writer = PcmRingWriter::open(shm).unwrap();
        assert_eq!(writer.layout(), layout);
        let mut next = 0.0f32;
        let mut expect = 0.0f32;
        for round in 0..20 {
            let frames: Vec<f32> = (0..6)
                .map(|_| {
                    next = (next + 0.01) % 0.9;
                    next
                })
                .collect();
            let wrote = writer.write(&frames);
            assert_eq!(wrote, 3, "round {round}");
            assert_eq!(writer.space(), 2);
            let mut out = [0f32; 10];
            assert_eq!(reader.read(&mut out), 3);
            for v in &out[..6] {
                expect = (expect + 0.01) % 0.9;
                assert!((v - expect).abs() < 1e-6, "{v} vs {expect}");
            }
            assert_eq!(writer.space(), 5);
        }
        assert_eq!(reader.overruns(), 0);
    }

    #[test]
    fn a_full_ring_takes_no_more() {
        let layout = PcmLayout::new(stereo(), 4).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        let mut writer = PcmRingWriter::open(shm).unwrap();
        assert_eq!(writer.write(&[0.5; 20]), 4);
        assert_eq!(writer.write(&[0.5; 2]), 0);
        // A partial frame is never written.
        let mut out = [0f32; 3];
        assert_eq!(reader.read(&mut out), 1);
        assert_eq!(writer.write(&[0.25; 3]), 1);
        assert!(!reader.ended());
        writer.end_of_stream();
        let mut rest = [0f32; 8];
        assert_eq!(reader.read(&mut rest), 4);
        assert!(reader.ended());
    }

    #[test]
    fn hostile_samples_and_positions_are_contained() {
        let layout = PcmLayout::new(stereo(), 8).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        // NaN, infinities and loud values become silence or full scale.
        let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 7.0, -7.0, 0.5];
        let mut raw = Vec::new();
        for v in bad {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        shm.write(HEADER_SIZE, &raw).unwrap();
        shm.write(WRITE_AT, &3u64.to_le_bytes()).unwrap();
        let mut out = [9f32; 6];
        assert_eq!(reader.read(&mut out), 3);
        assert_eq!(out, [0.0, 0.0, 0.0, 1.0, -1.0, 0.5]);
        // A write position far ahead (or behind) is an overrun, not a
        // read past the ring.
        for pos in [u64::MAX, 1 << 40, 2] {
            shm.write(WRITE_AT, &pos.to_le_bytes()).unwrap();
            let mut out = [0f32; 64];
            assert!(reader.read(&mut out) <= 8);
        }
        assert!(reader.overruns() >= 2);
        // Geometry changes in shared memory do not affect the reader.
        shm.write(CAPACITY_AT, &u32::MAX.to_le_bytes()).unwrap();
        shm.write(CHANNELS_AT, &99u32.to_le_bytes()).unwrap();
        assert_eq!(reader.layout(), layout);
    }

    #[test]
    fn hold_gain_and_discard() {
        let layout = PcmLayout::new(stereo(), 16).unwrap();
        let (shm, mut reader) = create(layout).unwrap();
        let mut writer = PcmRingWriter::open(shm.clone()).unwrap();
        assert_eq!(reader.gain(), 1.0);
        writer.set_gain(0.25);
        assert_eq!(reader.gain(), 0.25);
        writer.set_gain(f32::NAN);
        assert_eq!(reader.gain(), 0.0);
        shm.write(GAIN_AT, &7.5f32.to_bits().to_le_bytes()).unwrap();
        assert_eq!(reader.gain(), 1.0);
        assert_eq!(writer.write(&[0.5; 8]), 4);
        writer.set_hold(true);
        let mut out = [0f32; 32];
        assert_eq!(reader.read(&mut out), 0);
        assert!(!reader.ended());
        writer.set_hold(false);
        assert_eq!(reader.read(&mut out[..2]), 1);
        assert_eq!(writer.consumed(), 1);
        // A seek discards the three queued frames.
        assert_eq!(writer.discard_queued(), 4);
        assert_eq!(writer.write(&[0.75; 4]), 2);
        assert_eq!(reader.read(&mut out), 2);
        assert_eq!(out[0], 0.75);
        assert_eq!(writer.consumed(), 6);
        writer.end_of_stream();
        assert!(reader.ended());
        writer.resume_stream();
        assert!(!reader.ended());
        // A hostile discard position far ahead is ignored.
        shm.write(DISCARD_AT, &u64::MAX.to_le_bytes()).unwrap();
        writer.write(&[0.1; 2]);
        assert_eq!(reader.read(&mut out), 1);
    }

    #[test]
    fn headers_are_validated() {
        let layout = PcmLayout::new(stereo(), 100).unwrap();
        let good = layout.header();
        assert_eq!(PcmLayout::parse(&good, layout.byte_len()), Ok(layout));
        assert_eq!(
            PcmLayout::parse(&good, layout.byte_len() - 1),
            Err(RingError::Size)
        );
        let with = |at: usize, v: u32| {
            let mut h = good;
            put_u32(&mut h, at, v);
            PcmLayout::parse(&h, usize::MAX)
        };
        assert_eq!(with(0, 0), Err(RingError::Magic));
        assert_eq!(with(4, 1), Err(RingError::Version));
        assert_eq!(with(CHANNELS_AT, 0), Err(RingError::Field("channels")));
        assert_eq!(with(CHANNELS_AT, 9), Err(RingError::Field("channels")));
        assert_eq!(with(RATE_AT, 1), Err(RingError::Field("sample rate")));
        assert_eq!(with(CAPACITY_AT, 0), Err(RingError::Field("capacity")));
        assert_eq!(
            with(CAPACITY_AT, MAX_CAPACITY + 1),
            Err(RingError::Field("capacity"))
        );
        assert_eq!(PcmLayout::parse(&good[..10], 1000), Err(RingError::Size));
    }

    #[test]
    fn layouts_for_a_duration() {
        let l = PcmLayout::for_duration(stereo(), 0.5).unwrap();
        assert_eq!(l.capacity, 24_000);
        assert_eq!(l.byte_len(), HEADER_SIZE + 24_000 * 8);
        let mono = PcmFormat {
            sample_rate: 8_000,
            channels: 1,
        };
        assert_eq!(
            PcmLayout::for_duration(mono, 1e9).unwrap().capacity,
            320_000
        );
    }
}
