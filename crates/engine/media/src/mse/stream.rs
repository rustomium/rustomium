//! What the MSE byte-stream parsers produce, and their common driver
//! pieces (<https://w3c.github.io/media-source/#byte-stream-formats>).
//!
//! A parser is pushed appended bytes, split anywhere, and emits
//! initialization segments and coded frames as soon as they are complete;
//! incomplete input waits in a bounded buffer for the next push.

use crate::demux::{Container, DemuxError, TrackInfo};

/// Most bytes a parser holds back waiting for the rest of an element or
/// box (an initialization segment's `Tracks`/`moov`, a `moof`, a block).
pub const MAX_PENDING: usize = 64 << 20;

/// An initialization segment.
#[derive(Debug, Clone, PartialEq)]
pub struct InitSegment {
    /// The tracks; [`TrackInfo::id`] is the container's track number.
    pub tracks: Vec<TrackInfo>,
    /// The duration the container states, µs.
    pub duration_us: Option<i64>,
    /// The byte stream format.
    pub container: Container,
}

/// One coded frame, with the container's timestamps (µs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    /// The container's track number.
    pub track: u64,
    /// Presentation timestamp.
    pub pts: i64,
    /// Decode timestamp.
    pub dts: i64,
    /// Duration (> 0).
    pub duration: i64,
    /// A random access point.
    pub keyframe: bool,
    /// The frame's bytes.
    pub data: Vec<u8>,
    /// WebM `DiscardPadding`, µs.
    pub discard_padding: i64,
}

/// What a push produced.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// An initialization segment.
    Init(InitSegment),
    /// A coded frame of a media segment.
    Frame(RawFrame),
}

/// An MSE byte-stream parser.
pub trait ByteStream: Send {
    /// Parses appended bytes; complete segments and frames go to `out`.
    /// An error is MSE's "append error" (the parser must be reset).
    fn push(&mut self, data: &[u8], out: &mut Vec<StreamEvent>) -> Result<(), DemuxError>;
    /// Drops partial input (MSE's "reset parser state"); frames it held
    /// back for their duration are emitted first.
    fn reset(&mut self, out: &mut Vec<StreamEvent>);
    /// In the middle of a media segment (MSE's `PARSING_MEDIA_SEGMENT`).
    fn in_media_segment(&self) -> bool;
}

/// A parser for `container`.
pub fn parser_for(container: Container) -> Box<dyn ByteStream> {
    match container {
        Container::WebM => Box::new(super::webm::WebmStream::new()),
        Container::Mp4 => Box::new(super::fmp4::Fmp4Stream::new()),
    }
}

/// Bytes waiting for parsing: appended at the end, consumed at the front.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    buf: Vec<u8>,
    pos: usize,
    /// Bytes consumed since the parser started (the stream offset of the
    /// first pending byte).
    pub offset: u64,
}

impl Pending {
    pub(crate) fn push(&mut self, data: &[u8]) -> Result<(), DemuxError> {
        if self.pos > 0
            && (self.pos >= self.buf.len() / 2 || self.buf.len() + data.len() > MAX_PENDING)
        {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        if self.buf.len() - self.pos + data.len() > MAX_PENDING + super::MAX_SLACK {
            return Err(DemuxError::Corrupt("element too large".into()));
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// The bytes not consumed yet.
    pub(crate) fn data(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(crate) fn consume(&mut self, n: usize) {
        let n = n.min(self.len());
        self.pos += n;
        self.offset += n as u64;
    }

    pub(crate) fn clear(&mut self) {
        let n = self.len();
        self.consume(n);
        self.buf.clear();
        self.pos = 0;
    }
}

/// The duration of an Opus packet from its TOC byte (RFC 6716 §3.1), µs.
pub(crate) fn opus_packet_duration(packet: &[u8]) -> Option<i64> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    // Frame size in units of 2.5 ms.
    let units: i64 = match config {
        0..=11 => [4, 8, 16, 24][usize::from(config % 4)],
        12..=15 => [4, 8][usize::from(config % 2)],
        _ => [1, 2, 4, 8][usize::from(config % 4)],
    };
    let frames: i64 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => i64::from(*packet.get(1)? & 0x3F),
    };
    let us = units * 2500 * frames;
    // At most 120 ms per packet.
    (us > 0 && us <= 120_000).then_some(us)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_toc_durations() {
        // CELT 20 ms, one frame.
        assert_eq!(opus_packet_duration(&[0xF8, 0]), Some(20_000));
        // SILK 60 ms.
        assert_eq!(opus_packet_duration(&[0x18]), Some(60_000));
        // Code 3: three 20 ms CELT frames.
        assert_eq!(opus_packet_duration(&[0xFB, 0x03]), Some(60_000));
        assert_eq!(opus_packet_duration(&[0xFB, 0x00]), None);
        assert_eq!(opus_packet_duration(&[]), None);
    }

    #[test]
    fn pending_bytes() {
        let mut p = Pending::default();
        p.push(b"abcdef").unwrap();
        p.consume(4);
        assert_eq!(p.data(), b"ef");
        p.push(b"gh").unwrap();
        assert_eq!(p.data(), b"efgh");
        assert_eq!(p.offset, 4);
        p.clear();
        assert_eq!(p.len(), 0);
        assert_eq!(p.offset, 8);
    }
}
