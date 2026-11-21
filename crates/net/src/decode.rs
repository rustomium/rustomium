//! Content decoding (NET-008): gzip, deflate, br and zstd, all pure Rust.
//!
//! Spec: <https://fetch.spec.whatwg.org/#http-network-fetch> ("handle content
//! codings") and RFC 9110 §8.4. Decoders are fed small slices so the output
//! size limit is checked often (decompression bombs), every decoder error
//! becomes [`NetError::Decoding`], and a panic inside a third-party decoder
//! is caught and reported as an error too.

use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};

use flate2::write::{DeflateDecoder, GzDecoder, ZlibDecoder};

use crate::error::NetError;

/// Input is fed to decoders in slices of this size.
const FEED: usize = 512;

enum Stage {
    Gzip(GzDecoder<Vec<u8>>),
    /// `deflate` is meant to be zlib-wrapped but some servers send raw
    /// deflate; like browsers we look at the first two bytes to decide.
    DeflateUndecided(Vec<u8>),
    Zlib(ZlibDecoder<Vec<u8>>),
    RawDeflate(DeflateDecoder<Vec<u8>>),
    Brotli(Box<brotli_decompressor::DecompressorWriter<Vec<u8>>>),
    /// ruzstd only decodes from a reader, so zstd input is collected and
    /// decoded when the body ends.
    Zstd(Vec<u8>),
}

/// A chain of decoders for a `Content-Encoding` header.
pub(crate) struct ContentDecoder {
    /// In the order they are applied to the received bytes.
    stages: Vec<Stage>,
    limit: u64,
    produced: u64,
    failed: bool,
}

impl std::fmt::Debug for ContentDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentDecoder")
            .field("stages", &self.stages.len())
            .field("produced", &self.produced)
            .finish()
    }
}

/// The value sent in `Accept-Encoding`.
pub(crate) const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

fn decoding_error(e: impl std::fmt::Display) -> NetError {
    NetError::Decoding(e.to_string())
}

fn write_some<W: Write>(w: &mut W, mut input: &[u8]) -> Result<(), NetError> {
    while !input.is_empty() {
        match w.write(input) {
            // The stream ended; like browsers, ignore trailing bytes.
            Ok(0) => break,
            Ok(n) => input = &input[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(decoding_error(e)),
        }
    }
    Ok(())
}

fn zlib_header(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] & 0x0F == 8 && (u16::from(b[0]) << 8 | u16::from(b[1])) % 31 == 0
}

impl Stage {
    fn push(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), NetError> {
        match self {
            Stage::Gzip(d) => {
                write_some(d, input)?;
                out.append(d.get_mut());
            }
            Stage::DeflateUndecided(buf) => {
                buf.extend_from_slice(input);
                if buf.len() >= 2 {
                    let buf = std::mem::take(buf);
                    *self = if zlib_header(&buf) {
                        Stage::Zlib(ZlibDecoder::new(Vec::new()))
                    } else {
                        Stage::RawDeflate(DeflateDecoder::new(Vec::new()))
                    };
                    return self.push(&buf, out);
                }
            }
            Stage::Zlib(d) => {
                write_some(d, input)?;
                out.append(d.get_mut());
            }
            Stage::RawDeflate(d) => {
                write_some(d, input)?;
                out.append(d.get_mut());
            }
            Stage::Brotli(d) => {
                write_some(d.as_mut(), input)?;
                out.append(d.get_mut());
            }
            Stage::Zstd(buf) => buf.extend_from_slice(input),
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>, limit: u64) -> Result<(), NetError> {
        match self {
            // Truncated gzip/deflate streams are accepted with the bytes
            // decoded so far, as browsers do; corrupt data already failed in push.
            Stage::Gzip(d) => {
                let _ = d.try_finish();
                out.append(d.get_mut());
            }
            Stage::DeflateUndecided(buf) => {
                if !buf.is_empty() {
                    let buf = std::mem::take(buf);
                    *self = Stage::RawDeflate(DeflateDecoder::new(Vec::new()));
                    self.push(&buf, out)?;
                    return self.finish(out, limit);
                }
            }
            Stage::Zlib(d) => {
                let _ = d.try_finish();
                out.append(d.get_mut());
            }
            Stage::RawDeflate(d) => {
                let _ = d.try_finish();
                out.append(d.get_mut());
            }
            Stage::Brotli(d) => {
                d.flush().map_err(decoding_error)?;
                out.append(d.get_mut());
            }
            Stage::Zstd(buf) => {
                let mut src: &[u8] = buf;
                // A body may hold several concatenated frames.
                while !src.is_empty() {
                    let mut dec = ruzstd::decoding::StreamingDecoder::new(&mut src)
                        .map_err(decoding_error)?;
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        let n = dec.read(&mut chunk).map_err(decoding_error)?;
                        if n == 0 {
                            break;
                        }
                        out.extend_from_slice(&chunk[..n]);
                        if out.len() as u64 > limit {
                            return Err(NetError::BodyTooLarge);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl ContentDecoder {
    /// Builds a decoder for a `Content-Encoding` value. Returns `None` if no
    /// decoding is needed or a coding is unknown (the body is passed through,
    /// as browsers do).
    pub(crate) fn new(content_encoding: &str, limit: u64) -> Option<ContentDecoder> {
        let mut stages = Vec::new();
        // Codings are listed in the order they were applied; undo them in reverse.
        for coding in content_encoding.rsplit(',') {
            let stage = match coding.trim().to_ascii_lowercase().as_str() {
                "" | "identity" => continue,
                "gzip" | "x-gzip" => Stage::Gzip(GzDecoder::new(Vec::new())),
                "deflate" => Stage::DeflateUndecided(Vec::new()),
                "br" => Stage::Brotli(Box::new(brotli_decompressor::DecompressorWriter::new(
                    Vec::new(),
                    4096,
                ))),
                "zstd" => Stage::Zstd(Vec::new()),
                _ => return None,
            };
            stages.push(stage);
        }
        if stages.is_empty() {
            return None;
        }
        Some(ContentDecoder {
            stages,
            limit,
            produced: 0,
            failed: false,
        })
    }

    fn guarded<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, NetError>,
    ) -> Result<T, NetError> {
        if self.failed {
            return Err(NetError::Decoding("decoder already failed".into()));
        }
        let result = catch_unwind(AssertUnwindSafe(|| f(self)))
            .unwrap_or_else(|_| Err(NetError::Decoding("decoder panicked".into())));
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn run_stages(
        &mut self,
        from: usize,
        input: &[u8],
        finishing: bool,
    ) -> Result<Vec<u8>, NetError> {
        let mut data = input.to_vec();
        for i in from..self.stages.len() {
            let mut out = Vec::new();
            for piece in data.chunks(FEED) {
                self.stages[i].push(piece, &mut out)?;
                if (self.produced + out.len() as u64) > self.limit {
                    return Err(NetError::BodyTooLarge);
                }
            }
            if finishing {
                self.stages[i].finish(&mut out, self.limit.saturating_sub(self.produced))?;
            }
            data = out;
        }
        self.produced += data.len() as u64;
        if self.produced > self.limit {
            return Err(NetError::BodyTooLarge);
        }
        Ok(data)
    }

    /// Decodes the next received chunk.
    pub(crate) fn push(&mut self, input: &[u8]) -> Result<Vec<u8>, NetError> {
        self.guarded(|d| d.run_stages(0, input, false))
    }

    /// Signals the end of the body and returns any remaining output.
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, NetError> {
        self.guarded(|d| d.run_stages(0, &[], true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn decode_all(enc: &str, body: &[u8], limit: u64) -> Result<Vec<u8>, NetError> {
        let mut d = ContentDecoder::new(enc, limit).expect("known coding");
        let mut out = Vec::new();
        for chunk in body.chunks(7) {
            out.extend(d.push(chunk)?);
        }
        out.extend(d.finish()?);
        Ok(out)
    }

    #[test]
    fn gzip_and_deflate() {
        let text = b"hello hello hello hello world".repeat(50);
        assert_eq!(decode_all("gzip", &gzip(&text), 1 << 20).unwrap(), text);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(&text).unwrap();
        assert_eq!(
            decode_all("deflate", &z.finish().unwrap(), 1 << 20).unwrap(),
            text
        );
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), Compression::default());
        raw.write_all(&text).unwrap();
        assert_eq!(
            decode_all("deflate", &raw.finish().unwrap(), 1 << 20).unwrap(),
            text
        );
        // Two codings: gzip applied twice.
        assert_eq!(
            decode_all("gzip, gzip", &gzip(&gzip(&text)), 1 << 20).unwrap(),
            text
        );
    }

    #[test]
    fn brotli_and_zstd() {
        // "hello" compressed with brotli (quality 11).
        let br = [0x0b, 0x02, 0x80, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x03];
        assert_eq!(decode_all("br", &br, 1024).unwrap(), b"hello");
        // "hello\n" compressed with `zstd`.
        let zst = [
            0x28, 0xb5, 0x2f, 0xfd, 0x24, 0x06, 0x31, 0x00, 0x00, 0x68, 0x65, 0x6c, 0x6c, 0x6f,
            0x0a, 0xd8, 0x6a, 0x2e, 0x5b,
        ];
        assert_eq!(decode_all("zstd", &zst, 1024).unwrap(), b"hello\n");
    }

    #[test]
    fn hostile_input_is_an_error() {
        assert!(matches!(
            decode_all("gzip", b"\x1f\x8bnot gzip at all", 1024),
            Err(NetError::Decoding(_))
        ));
        assert!(decode_all("br", b"\xff\xff\xff\xff garbage", 1024).is_err());
        assert!(decode_all("zstd", b"garbage!", 1024).is_err());
        // A bomb: 10 MB of zeros compressed, with a 1 MB limit.
        let bomb = gzip(&vec![0u8; 10 << 20]);
        assert_eq!(
            decode_all("gzip", &bomb, 1 << 20),
            Err(NetError::BodyTooLarge)
        );
        // Random bytes never panic.
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        for enc in ["gzip", "deflate", "br", "zstd"] {
            for _ in 0..200 {
                let body: Vec<u8> = (0..64)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state as u8
                    })
                    .collect();
                let _ = decode_all(enc, &body, 1 << 20);
            }
        }
        assert!(ContentDecoder::new("identity", 10).is_none());
        assert!(ContentDecoder::new("compress", 10).is_none());
    }
}
