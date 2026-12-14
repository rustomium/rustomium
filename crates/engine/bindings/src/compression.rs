//! The codecs behind `CompressionStream` / `DecompressionStream`
//! (<https://compression.spec.whatwg.org/>): `"gzip"`, `"deflate"` (zlib)
//! and `"deflate-raw"`, chunk by chunk over `flate2`'s pure-Rust backend.
//! The streams themselves are in `streams.js`.
//!
//! The script side pushes one input chunk at a time ([`StreamCodec::push`]) and then
//! pulls its output in pieces of at most [`OUT_CHUNK`] bytes ([`StreamCodec::pull`])
//! until there is none left, enqueueing each piece on the readable side and
//! waiting for the reader whenever several are queued. Decompression only
//! runs as far as the pulled output needs, so a small input that inflates to
//! gigabytes (a "decompression bomb") is never held in memory at once: it
//! streams out at the pace the page reads it.

use std::io::Write;

use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use flate2::{Compression, Crc, Decompress, FlushDecompress, Status};
use oxide_js::vm::object::{ArrayBufferData, HostClass, HostData, HostPayload, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

/// Largest output piece returned by one [`StreamCodec::pull`].
pub const OUT_CHUNK: usize = 64 * 1024;

static CODEC_CLASS: HostClass = HostClass {
    name: "CompressionCodec",
    parent: None,
    exotic: None,
};

/// A compression format of the Compression Streams standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// RFC 1952 (gzip).
    Gzip,
    /// RFC 1950 (zlib).
    Deflate,
    /// RFC 1951 (raw DEFLATE).
    DeflateRaw,
}

impl Format {
    /// The format named `s` (exact, case-sensitive match).
    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "gzip" => Some(Format::Gzip),
            "deflate" => Some(Format::Deflate),
            "deflate-raw" => Some(Format::DeflateRaw),
            _ => None,
        }
    }
}

/// Why decompression failed (reported as a `TypeError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecError(pub &'static str);

/// zlib's `OS_CODE` (`zutil.h`): the gzip header's OS byte.
const GZIP_OS: u8 = if cfg!(windows) {
    10
} else if cfg!(target_os = "macos") {
    19
} else {
    3
};

enum Encoder {
    Gzip(GzEncoder<Vec<u8>>),
    Deflate(ZlibEncoder<Vec<u8>>),
    DeflateRaw(DeflateEncoder<Vec<u8>>),
}

impl Encoder {
    fn new(f: Format) -> Encoder {
        let level = Compression::default();
        match f {
            // The header zlib (and so Chrome) writes: no name or time,
            // XFL 0 at the default level, and zlib's OS code for this
            // system (flate2 says 255, "unknown").
            Format::Gzip => Encoder::Gzip(
                flate2::GzBuilder::new()
                    .operating_system(GZIP_OS)
                    .write(Vec::new(), level),
            ),
            Format::Deflate => Encoder::Deflate(ZlibEncoder::new(Vec::new(), level)),
            Format::DeflateRaw => Encoder::DeflateRaw(DeflateEncoder::new(Vec::new(), level)),
        }
    }

    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Encoder::Gzip(e) => e.write_all(data),
            Encoder::Deflate(e) => e.write_all(data),
            Encoder::DeflateRaw(e) => e.write_all(data),
        }
    }

    fn finish(&mut self) -> std::io::Result<()> {
        match self {
            Encoder::Gzip(e) => e.try_finish(),
            Encoder::Deflate(e) => e.try_finish(),
            Encoder::DeflateRaw(e) => e.try_finish(),
        }
    }

    fn out(&mut self) -> &mut Vec<u8> {
        match self {
            Encoder::Gzip(e) => e.get_mut(),
            Encoder::Deflate(e) => e.get_mut(),
            Encoder::DeflateRaw(e) => e.get_mut(),
        }
    }
}

/// Where a gzip decoder is in its member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GzPhase {
    /// Reading the header (bytes collected so far in `header`).
    Header,
    /// Inflating the DEFLATE body.
    Body,
    /// Reading the 8-byte trailer (CRC-32, ISIZE).
    Trailer,
}

struct Decoder {
    format: Format,
    inflate: Decompress,
    /// Gzip only: phase, header/trailer bytes, CRC of the output.
    phase: GzPhase,
    header: Vec<u8>,
    crc: Crc,
    /// The compressed stream (and gzip trailer) ended.
    done: bool,
}

impl Decoder {
    fn new(format: Format) -> Decoder {
        Decoder {
            format,
            // zlib header and Adler-32 checked by the inflater for
            // "deflate"; gzip framing handled here around raw DEFLATE.
            inflate: Decompress::new(format == Format::Deflate),
            phase: if format == Format::Gzip {
                GzPhase::Header
            } else {
                GzPhase::Body
            },
            header: Vec::new(),
            crc: Crc::new(),
            done: false,
        }
    }

    /// Consumes header bytes from `input`; whether the header is complete.
    fn gzip_header(&mut self, input: &[u8], pos: &mut usize) -> Result<bool, CodecError> {
        while *pos < input.len() {
            self.header.push(input[*pos]);
            *pos += 1;
            let h = &self.header;
            if h.len() == 2 && h[..] != [0x1f, 0x8b] {
                return Err(CodecError("invalid gzip header"));
            }
            if h.len() == 3 && h[2] != 8 {
                return Err(CodecError("unsupported gzip compression method"));
            }
            if h.len() == 4 && h[3] & 0xe0 != 0 {
                return Err(CodecError("invalid gzip header flags"));
            }
            if h.len() >= 10 && gzip_header_len(h) == Some(h.len()) {
                if h[3] & 2 != 0 {
                    // FHCRC: the low 16 bits of the header's CRC-32.
                    let n = h.len() - 2;
                    let mut c = Crc::new();
                    c.update(&h[..n]);
                    if c.sum() as u16 != u16::from_le_bytes([h[n], h[n + 1]]) {
                        return Err(CodecError("gzip header checksum mismatch"));
                    }
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Inflates from `input[*pos..]` into `out[*filled..]`.
    fn run(
        &mut self,
        input: &[u8],
        pos: &mut usize,
        out: &mut [u8],
        filled: &mut usize,
    ) -> Result<(), CodecError> {
        loop {
            if self.done {
                if *pos < input.len() {
                    return Err(CodecError(
                        "trailing data after the end of the compressed stream",
                    ));
                }
                return Ok(());
            }
            match self.phase {
                GzPhase::Header => {
                    if !self.gzip_header(input, pos)? {
                        return Ok(());
                    }
                    self.header.clear();
                    self.phase = GzPhase::Body;
                }
                GzPhase::Trailer => {
                    while self.header.len() < 8 && *pos < input.len() {
                        self.header.push(input[*pos]);
                        *pos += 1;
                    }
                    if self.header.len() < 8 {
                        return Ok(());
                    }
                    let t = &self.header;
                    let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
                    let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
                    if crc != self.crc.sum() || size != self.crc.amount() {
                        return Err(CodecError("gzip checksum mismatch"));
                    }
                    self.done = true;
                }
                GzPhase::Body => {
                    if *filled == out.len() {
                        return Ok(());
                    }
                    let (in0, out0) = (self.inflate.total_in(), self.inflate.total_out());
                    let r = self.inflate.decompress(
                        &input[*pos..],
                        &mut out[*filled..],
                        FlushDecompress::None,
                    );
                    let used = (self.inflate.total_in() - in0) as usize;
                    let made = (self.inflate.total_out() - out0) as usize;
                    *pos += used;
                    if self.format == Format::Gzip {
                        self.crc.update(&out[*filled..*filled + made]);
                    }
                    *filled += made;
                    match r {
                        Ok(Status::StreamEnd) => {
                            if self.format == Format::Gzip {
                                self.phase = GzPhase::Trailer;
                            } else {
                                self.done = true;
                            }
                        }
                        Ok(_) => {
                            if used == 0 && made == 0 {
                                return Ok(());
                            }
                        }
                        Err(_) => return Err(CodecError("invalid compressed data")),
                    }
                }
            }
        }
    }
}

/// The length of the complete gzip header in `h` (at least 10 bytes),
/// `None` while optional fields are still incomplete.
fn gzip_header_len(h: &[u8]) -> Option<usize> {
    let flags = h[3];
    let mut n = 10;
    if flags & 4 != 0 {
        if h.len() < n + 2 {
            return None;
        }
        n += 2 + usize::from(u16::from_le_bytes([h[n], h[n + 1]]));
        if h.len() < n {
            return None;
        }
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            let z = h.get(n..)?.iter().position(|&b| b == 0)?;
            n += z + 1;
        }
    }
    if flags & 2 != 0 {
        n += 2;
    }
    (h.len() >= n).then_some(n)
}

enum Codec {
    Compress {
        enc: Box<Encoder>,
        /// Bytes of `enc`'s output already handed out.
        taken: usize,
        finished: bool,
    },
    Decompress {
        dec: Box<Decoder>,
        input: Vec<u8>,
        pos: usize,
    },
    /// Failed or finished.
    Closed,
}

impl std::fmt::Debug for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Codec::Compress { .. } => "Codec::Compress",
            Codec::Decompress { .. } => "Codec::Decompress",
            Codec::Closed => "Codec::Closed",
        })
    }
}

impl Codec {
    fn new(format: Format, decompress: bool) -> Codec {
        if decompress {
            Codec::Decompress {
                dec: Box::new(Decoder::new(format)),
                input: Vec::new(),
                pos: 0,
            }
        } else {
            Codec::Compress {
                enc: Box::new(Encoder::new(format)),
                taken: 0,
                finished: false,
            }
        }
    }

    /// Adds an input chunk.
    fn push(&mut self, data: &[u8]) -> Result<(), CodecError> {
        match self {
            Codec::Compress { enc, taken, .. } => {
                // Drop output already handed out before adding more.
                enc.out().drain(..*taken);
                *taken = 0;
                enc.write(data)
                    .map_err(|_| CodecError("compression failed"))
            }
            Codec::Decompress { input, pos, .. } => {
                input.drain(..*pos);
                *pos = 0;
                input.extend_from_slice(data);
                Ok(())
            }
            Codec::Closed => Err(CodecError("the stream is closed")),
        }
    }

    /// The next piece of output (at most [`OUT_CHUNK`] bytes), `None` when
    /// all input pushed so far is processed. With `last`, the input has
    /// ended: compression writes its trailer, and decompression fails if
    /// the compressed stream is incomplete.
    fn pull(&mut self, last: bool) -> Result<Option<Vec<u8>>, CodecError> {
        let r = match self {
            Codec::Compress {
                enc,
                taken,
                finished,
            } => {
                if last && !*finished {
                    *finished = true;
                    enc.finish().map_err(|_| CodecError("compression failed"))?;
                }
                let out = enc.out();
                let n = (out.len() - *taken).min(OUT_CHUNK);
                let piece = out[*taken..*taken + n].to_vec();
                *taken += n;
                Ok((n > 0).then_some(piece))
            }
            Codec::Decompress { dec, input, pos } => {
                let mut out = vec![0; OUT_CHUNK];
                let mut filled = 0;
                dec.run(input, pos, &mut out, &mut filled)?;
                out.truncate(filled);
                if *pos == input.len() {
                    input.clear();
                    *pos = 0;
                }
                if out.is_empty() && last && !dec.done {
                    Err(CodecError("the compressed stream is truncated"))
                } else {
                    Ok((!out.is_empty()).then_some(out))
                }
            }
            Codec::Closed => Ok(None),
        };
        if r.is_err() || (last && matches!(r, Ok(None))) {
            *self = Codec::Closed;
        }
        r
    }
}

/// A chunk-wise compressor / decompressor (for tests and embedders; the
/// script side uses the same code through its natives).
#[derive(Debug)]
pub struct StreamCodec(Codec);

impl StreamCodec {
    /// A compressor (`decompress` false) or decompressor for `format`.
    pub fn new(format: Format, decompress: bool) -> StreamCodec {
        StreamCodec(Codec::new(format, decompress))
    }

    /// Adds an input chunk.
    pub fn push(&mut self, data: &[u8]) -> Result<(), CodecError> {
        self.0.push(data)
    }

    /// The next piece of output (see the module docs); `last` once the
    /// input has ended.
    pub fn pull(&mut self, last: bool) -> Result<Option<Vec<u8>>, CodecError> {
        self.0.pull(last)
    }
}

#[derive(Debug)]
struct CodecPayload(StreamCodec);
impl HostPayload for CodecPayload {}

fn codec_of<'a>(vm: &'a mut Vm, v: &Value) -> Option<&'a mut StreamCodec> {
    let Value::Object(o) = v else { return None };
    vm.host_data_mut(*o)?
        .payload_mut::<CodecPayload>()
        .map(|p| &mut p.0)
}

/// `create(format, decompress)`: a codec handle, or null for an unknown
/// format.
fn n_create(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?.to_rust_string();
    let Some(format) = Format::parse(&name) else {
        return Ok(Value::Null);
    };
    let decompress = matches!(c.arg(1), Value::Bool(true));
    let mut hd = HostData::new(&CODEC_CLASS);
    hd.payload = Some(Box::new(CodecPayload(StreamCodec::new(format, decompress))));
    let proto = vm.current_realm().intrinsics.object_prototype;
    Ok(Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::Host(Box::new(hd)),
    )))
}

/// `push(codec, arrayBuffer)`: adds an input chunk (the script side copies
/// it into a fresh `ArrayBuffer`).
fn n_push(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let data = match c.arg(1) {
        Value::Object(o) => match &mut vm.obj_mut(o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.take_vec().unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let r = match codec_of(vm, &c.arg(0)) {
        Some(codec) => codec.push(&data),
        None => return Err(vm.type_error("not a compression codec")),
    };
    r.map_err(|e| vm.type_error(e.0))?;
    Ok(Value::Undefined)
}

/// `pull(codec, last)`: the next output piece as an `ArrayBuffer`, or null.
fn n_pull(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let last = matches!(c.arg(1), Value::Bool(true));
    let r = match codec_of(vm, &c.arg(0)) {
        Some(codec) => codec.pull(last),
        None => return Err(vm.type_error("not a compression codec")),
    };
    match r {
        Ok(Some(bytes)) => {
            let proto = vm.current_realm().intrinsics.array_buffer_prototype;
            Ok(Value::Object(vm.new_object_with(
                Some(proto),
                ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
                    bytes: Some(bytes).into(),
                    max_len: None,
                    shared: false,
                    detach_key: Value::Undefined,
                })),
            )))
        }
        Ok(None) => Ok(Value::Null),
        Err(e) => Err(vm.type_error(e.0)),
    }
}

/// The natives `streams.js` receives (as `N.zCreate`, `N.zPush`,
/// `N.zPull`).
pub(crate) const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("zCreate", 2, n_create),
    ("zPush", 2, n_push),
    ("zPull", 2, n_pull),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn run(format: Format, decompress: bool, chunks: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
        let mut c = StreamCodec::new(format, decompress);
        let mut out = Vec::new();
        for ch in chunks {
            c.push(ch)?;
            while let Some(p) = c.pull(false)? {
                assert!(p.len() <= OUT_CHUNK);
                out.extend(p);
            }
        }
        while let Some(p) = c.pull(true)? {
            out.extend(p);
        }
        Ok(out)
    }

    fn data() -> Vec<u8> {
        (0..300_000u32)
            .map(|i| (i * 7 % 251) as u8 ^ (i / 1000) as u8)
            .collect()
    }

    #[test]
    fn round_trips_in_every_format_and_chunking() {
        let d = data();
        for f in [Format::Gzip, Format::Deflate, Format::DeflateRaw] {
            let z = run(f, false, &[&d[..1000], &d[1000..], &[]]).unwrap();
            assert_eq!(run(f, true, &[&z]).unwrap(), d, "{f:?}");
            let bytes: Vec<&[u8]> = z.chunks(1).collect();
            assert_eq!(run(f, true, &bytes).unwrap(), d, "{f:?} byte by byte");
            assert_eq!(run(f, true, &[&run(f, false, &[]).unwrap()]).unwrap(), b"");
        }
    }

    #[test]
    fn gzip_header_is_zlibs() {
        // Chrome's header for the same input: no flags, mtime 0, XFL 0,
        // zlib's OS code.
        let z = run(Format::Gzip, false, &[b"hello"]).unwrap();
        assert_eq!(&z[..10], &[31, 139, 8, 0, 0, 0, 0, 0, 0, GZIP_OS]);
    }

    #[test]
    fn reads_what_other_encoders_write() {
        let d = data();
        let mut e = GzEncoder::new(Vec::new(), Compression::best());
        e.write_all(&d).unwrap();
        let gz = e.finish().unwrap();
        assert_eq!(run(Format::Gzip, true, &[&gz]).unwrap(), d);
        // Header with FEXTRA, FNAME, FCOMMENT and FHCRC.
        let mut e = flate2::GzBuilder::new()
            .extra(vec![1, 2, 3])
            .filename("a.txt")
            .comment("hi")
            .write(Vec::new(), Compression::fast());
        e.write_all(b"hello").unwrap();
        let mut gz = e.finish().unwrap();
        assert_eq!(run(Format::Gzip, true, &[&gz]).unwrap(), b"hello");
        let chunks: Vec<&[u8]> = gz.chunks(1).collect();
        assert_eq!(run(Format::Gzip, true, &chunks).unwrap(), b"hello");
        // Our output reads back with flate2's decoder.
        gz = run(Format::Gzip, false, &[&d]).unwrap();
        let mut back = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut back)
            .unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn rejects_corrupt_truncated_and_trailing_data() {
        let d = b"hello hello hello hello".to_vec();
        for f in [Format::Gzip, Format::Deflate, Format::DeflateRaw] {
            let z = run(f, false, &[&d]).unwrap();
            assert!(
                run(f, true, &[&z[..z.len() - 1]]).is_err(),
                "{f:?} truncated"
            );
            let mut t = z.clone();
            t.push(0);
            assert!(run(f, true, &[&t]).is_err(), "{f:?} trailing");
            assert!(run(f, true, &[&z, &[1]]).is_err(), "{f:?} trailing chunk");
            assert!(
                run(f, true, &[b"not compressed at all"]).is_err(),
                "{f:?} junk"
            );
        }
        let mut gz = run(Format::Gzip, false, &[&d]).unwrap();
        let n = gz.len();
        gz[n - 6] ^= 1; // CRC
        assert!(run(Format::Gzip, true, &[&gz]).is_err());
    }

    #[test]
    fn bombs_inflate_in_bounded_pieces() {
        // 64 MiB of zeros compress to ~64 KiB; each pull stays bounded.
        let zeros = vec![0u8; 1 << 20];
        let mut c = StreamCodec::new(Format::Gzip, false);
        for _ in 0..64 {
            c.push(&zeros).unwrap();
        }
        let mut z = Vec::new();
        while let Some(p) = c.pull(true).unwrap() {
            z.extend(p);
        }
        let mut d = StreamCodec::new(Format::Gzip, true);
        d.push(&z).unwrap();
        let mut total = 0usize;
        while let Some(p) = d.pull(true).unwrap() {
            assert!(p.len() <= OUT_CHUNK);
            total += p.len();
        }
        assert_eq!(total, 64 << 20);
    }
}
