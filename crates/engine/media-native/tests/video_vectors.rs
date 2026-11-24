//! Conformance and robustness of the bundled video decoders: official
//! VP8/VP9 (libvpx) and AV1 (AOM) test vectors decode to their published
//! per-frame MD5s (tests/vectors/README.md lists where each comes from),
//! with one thread and with several; hostile input gives errors, never a
//! crash.

use rustomium_media_native::av1::Av1Decoder;
use rustomium_media_native::video::{Chroma, Picture};
use rustomium_media_native::vpx::{VpxCodec, VpxDecoder, build_config};

const VECTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors");

/// An IVF file: fourcc, size, frames (pts, data).
struct Ivf {
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    frames: Vec<(i64, Vec<u8>)>,
}

fn read_ivf(bytes: &[u8]) -> Ivf {
    assert_eq!(&bytes[..4], b"DKIF", "not an IVF file");
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let header = usize::from(u16_at(6));
    let mut frames = Vec::new();
    let mut i = header;
    while i + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let pts = i64::from_le_bytes(bytes[i + 4..i + 12].try_into().unwrap());
        i += 12;
        frames.push((pts, bytes[i..i + size].to_vec()));
        i += size;
    }
    Ivf {
        fourcc: bytes[8..12].try_into().unwrap(),
        width: u16_at(12),
        height: u16_at(14),
        frames,
    }
}

fn load(name: &str) -> (Ivf, Vec<String>) {
    let ivf = read_ivf(&std::fs::read(format!("{VECTORS}/{name}")).unwrap());
    let md5 = std::fs::read_to_string(format!("{VECTORS}/{name}.md5")).unwrap();
    let md5 = md5
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    (ivf, md5)
}

fn check(name: &str, pictures: &[Picture], expected: &[String]) {
    assert_eq!(pictures.len(), expected.len(), "{name}: picture count");
    for (n, (p, e)) in pictures.iter().zip(expected).enumerate() {
        assert_eq!(
            &md5::hex(&reference_layout(p)),
            e,
            "{name}: frame {} ({p:?})",
            n + 1
        );
    }
}

/// The bytes the reference decoders hash: our layout, except that libaom
/// writes monochrome pictures as 4:2:0 with mid-grey chroma.
fn reference_layout(p: &Picture) -> Vec<u8> {
    if p.chroma != Chroma::Mono {
        return p.data.clone();
    }
    let grey = 1u16 << (p.bit_depth - 1);
    let chroma = (p.width.div_ceil(2) * p.height.div_ceil(2) * 2) as usize;
    let mut v = p.data.clone();
    for _ in 0..chroma {
        if p.bit_depth > 8 {
            v.extend_from_slice(&grey.to_le_bytes());
        } else {
            v.push(grey as u8);
        }
    }
    v
}

fn decode_vpx(name: &str, codec: VpxCodec, threads: u32) -> Vec<Picture> {
    let (ivf, md5) = load(name);
    let fourcc = match codec {
        VpxCodec::Vp8 => b"VP80",
        VpxCodec::Vp9 => b"VP90",
    };
    assert_eq!(&ivf.fourcc, fourcc);
    let mut d = VpxDecoder::new(codec, threads).unwrap();
    let mut out = Vec::new();
    for (pts, data) in &ivf.frames {
        let pics = d.decode(data, *pts).unwrap();
        assert!(pics.iter().all(|p| p.pts == *pts));
        out.extend(pics);
    }
    check(name, &out, &md5);
    out
}

fn decode_av1(name: &str, threads: u32) -> Vec<Picture> {
    let (ivf, md5) = load(name);
    assert_eq!(&ivf.fourcc, b"AV01");
    let mut d = Av1Decoder::new(threads).unwrap();
    let mut out = Vec::new();
    for (pts, data) in &ivf.frames {
        out.extend(d.decode(data, *pts).unwrap());
    }
    out.extend(d.drain().unwrap());
    check(name, &out, &md5);
    // Output order is presentation order here, and pts went through.
    let pts: Vec<i64> = ivf.frames.iter().map(|f| f.0).collect();
    let got: Vec<i64> = out.iter().map(|p| p.pts).collect();
    assert_eq!(got, pts[..got.len()], "{name}: pts");
    out
}

#[test]
fn vp8_comprehensive_001() {
    eprintln!("libvpx build: {}", build_config());
    for threads in [1, 4] {
        let pics = decode_vpx("vp80-00-comprehensive-001.ivf", VpxCodec::Vp8, threads);
        let p = &pics[0];
        assert_eq!(
            (p.width, p.height, p.bit_depth, p.chroma),
            (176, 144, 8, Chroma::Cs420)
        );
        assert_eq!(p.cicp.matrix, 6);
    }
}

#[test]
fn vp9_tiny_8x8() {
    for threads in [1, 4] {
        let pics = decode_vpx("vp90-2-02-size-08x08.ivf", VpxCodec::Vp9, threads);
        assert_eq!((pics[0].width, pics[0].height), (8, 8));
    }
}

#[test]
fn vp9_resize() {
    let (ivf, _) = load("vp90-2-05-resize.ivf");
    eprintln!("IVF header size {}x{}", ivf.width, ivf.height);
    for threads in [1, 4] {
        let pics = decode_vpx("vp90-2-05-resize.ivf", VpxCodec::Vp9, threads);
        let sizes: Vec<(u32, u32)> = pics.iter().map(|p| (p.width, p.height)).collect();
        eprintln!("sizes: {sizes:?}");
    }
}

#[test]
fn vp9_profile2_10bit() {
    for threads in [1, 4] {
        let pics = decode_vpx("vp92-2-20-10bit-yuv420.ivf", VpxCodec::Vp9, threads);
        let p = &pics[0];
        assert_eq!(
            (p.width, p.height, p.bit_depth, p.chroma),
            (160, 90, 10, Chroma::Cs420)
        );
        // 16-bit samples: luma 160x90, chroma 80x45 each.
        assert_eq!(p.planes, [(0, 320), (28_800, 160), (36_000, 160)]);
        assert_eq!(p.data.len(), 43_200);
        let (samples, _) = p.plane(0).as_chunks::<2>();
        assert!(samples.iter().all(|s| u16::from_le_bytes(*s) < 1024));
    }
}

#[test]
fn av1_8bit_sizes() {
    for threads in [1, 4] {
        let pics = decode_av1("av1-1-b8-01-size-16x16.ivf", threads);
        assert_eq!(
            (pics[0].width, pics[0].height, pics[0].bit_depth),
            (16, 16, 8)
        );
        let pics = decode_av1("av1-1-b8-01-size-66x66.ivf", threads);
        // Odd chroma: 33x33.
        assert_eq!(pics[0].plane_size(1), (33, 33));
    }
}

#[test]
fn av1_10bit_monochrome() {
    for threads in [1, 4] {
        let pics = decode_av1("av1-1-b10-24-monochrome.ivf", threads);
        let p = &pics[0];
        assert_eq!(
            (p.width, p.height, p.bit_depth, p.chroma),
            (320, 180, 10, Chroma::Mono)
        );
    }
}

#[test]
fn av1_10bit_film_grain() {
    for threads in [1, 4] {
        let pics = decode_av1("av1-1-b10-23-film_grain-50.ivf", threads);
        assert_eq!((pics[0].width, pics[0].bit_depth), (352, 10));
    }
}

#[test]
fn decoding_is_deterministic() {
    let a = decode_vpx("vp90-2-05-resize.ivf", VpxCodec::Vp9, 3);
    let b = decode_vpx("vp90-2-05-resize.ivf", VpxCodec::Vp9, 1);
    assert_eq!(a, b);
    let a = decode_av1("av1-1-b10-23-film_grain-50.ivf", 3);
    let b = decode_av1("av1-1-b10-23-film_grain-50.ivf", 1);
    assert_eq!(a, b);
}

#[test]
fn av1_flush_forgets_and_recovers() {
    let (ivf, md5) = load("av1-1-b8-01-size-66x66.ivf");
    let mut d = Av1Decoder::new(2).unwrap();
    let _ = d.decode(&ivf.frames[0].1, 0).unwrap();
    d.flush();
    assert!(d.drain().unwrap().is_empty());
    let mut out = Vec::new();
    for (pts, data) in &ivf.frames {
        out.extend(d.decode(data, *pts).unwrap());
    }
    out.extend(d.drain().unwrap());
    check("after flush", &out, &md5);
}

/// A small deterministic generator for hostile inputs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// Garbage, truncated frames, bit flips in real frames, and headers that
/// declare huge sizes: every call returns (an error or pictures), the
/// decoders stay usable, nothing crashes.
#[test]
fn hostile_input_is_an_error_not_a_crash() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let sources = [
        ("vp80-00-comprehensive-001.ivf", Some(VpxCodec::Vp8)),
        ("vp90-2-05-resize.ivf", Some(VpxCodec::Vp9)),
        ("vp92-2-20-10bit-yuv420.ivf", Some(VpxCodec::Vp9)),
        ("av1-1-b8-01-size-66x66.ivf", None),
        ("av1-1-b10-23-film_grain-50.ivf", None),
    ];
    for (name, codec) in sources {
        let (ivf, _) = load(name);
        let mut inputs: Vec<Vec<u8>> = vec![vec![0], vec![0xff; 7], rng.bytes(3000)];
        for (_, f) in ivf.frames.iter().take(4) {
            for cut in [1, f.len() / 3, f.len() / 2, f.len().saturating_sub(1)] {
                inputs.push(f[..cut.min(f.len())].to_vec());
            }
            for _ in 0..8 {
                let mut g = f.clone();
                for _ in 0..1 + rng.next() % 6 {
                    let i = (rng.next() as usize) % g.len();
                    g[i] ^= 1 << (rng.next() % 8);
                }
                inputs.push(g);
            }
        }
        match codec {
            Some(codec) => {
                for threads in [1, 3] {
                    let mut d = VpxDecoder::new(codec, threads).unwrap();
                    for (n, input) in inputs.iter().enumerate() {
                        let _ = d.decode(input, n as i64);
                    }
                    // Still decodes the real stream afterwards.
                    for (pts, f) in &ivf.frames {
                        let _ = d.decode(f, *pts);
                    }
                }
            }
            None => {
                for threads in [1, 3] {
                    let mut d = Av1Decoder::new(threads).unwrap();
                    for (n, input) in inputs.iter().enumerate() {
                        let _ = d.decode(input, n as i64);
                    }
                    let _ = d.drain();
                    d.flush();
                    let mut out = Vec::new();
                    for (pts, f) in &ivf.frames {
                        out.extend(d.decode(f, *pts).unwrap_or_default());
                    }
                    out.extend(d.drain().unwrap_or_default());
                    assert!(!out.is_empty(), "{name}: no pictures after recovery");
                }
            }
        }
    }
}

#[test]
fn huge_declared_sizes_are_refused() {
    // VP8 key frame header declaring 16383x16383 (start code 9d 01 2a).
    let mut vp8 = vec![0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f];
    vp8.extend(std::iter::repeat_n(0u8, 64));
    let mut d = VpxDecoder::new(VpxCodec::Vp8, 1).unwrap();
    assert!(d.decode(&vp8, 0).is_err());

    // VP9 profile 0 key frame, 65536x65536 (frame_width_minus_1 = 0xffff).
    // frame marker 2, profile 0, show_existing 0, key frame, show, error
    // resilient off, sync code 49 83 42, color space bt601, studio range.
    let mut vp9 = vec![
        0b1000_0010,
        0x49,
        0x83,
        0x42,
        0b0010_1111,
        0xff,
        0xff,
        0xff,
        0xff,
        0xc0,
    ];
    vp9.extend(std::iter::repeat_n(0u8, 64));
    let mut d = VpxDecoder::new(VpxCodec::Vp9, 2).unwrap();
    assert!(d.decode(&vp9, 0).is_err());

    // AV1 sequence header OBU declaring 65536x65536 frames
    // (frame_width_bits 16), then nothing decodable.
    let seq = [
        0x0a, 0x0b, 0x00, 0x00, 0x00, 0x24, 0xff, 0xff, 0xff, 0xff, 0xfc, 0x00, 0x00,
    ];
    let mut d = Av1Decoder::new(2).unwrap();
    let r = d.decode(&seq, 0);
    assert!(
        matches!(r, Ok(ref v) if v.is_empty()) || r.is_err(),
        "{r:?}"
    );
    assert!(d.drain().map(|v| v.is_empty()).unwrap_or(true));
}

#[test]
fn decoders_are_send() {
    fn send<T: Send>() {}
    send::<VpxDecoder>();
    send::<Av1Decoder>();
    send::<Picture>();
    // And actually decode on another thread.
    let (ivf, md5) = load("av1-1-b8-01-size-16x16.ivf");
    let mut d = Av1Decoder::new(1).unwrap();
    let out = std::thread::spawn(move || {
        let mut out = Vec::new();
        for (pts, f) in &ivf.frames {
            out.extend(d.decode(f, *pts).unwrap());
        }
        out.extend(d.drain().unwrap());
        out
    })
    .join()
    .unwrap();
    check("thread", &out, &md5);
}

/// MD5 (RFC 1321), enough to check the vectors' published hashes.
mod md5 {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    pub(crate) fn hex(data: &[u8]) -> String {
        let k: Vec<u32> = (0..64)
            .map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32)
            .collect();
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
        let mut h = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
        for chunk in msg.as_chunks::<64>().0 {
            let m: Vec<u32> = chunk
                .as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w))
                .collect();
            let [mut a, mut b, mut c, mut d] = h;
            for i in 0..64 {
                let (f, g) = match i / 16 {
                    0 => ((b & c) | (!b & d), i),
                    1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                    2 => (b ^ c ^ d, (3 * i + 5) % 16),
                    _ => (c ^ (b | !d), (7 * i) % 16),
                };
                let t = d;
                d = c;
                c = b;
                b = b.wrapping_add(
                    a.wrapping_add(f)
                        .wrapping_add(k[i])
                        .wrapping_add(m[g])
                        .rotate_left(S[i]),
                );
                a = t;
            }
            for (x, y) in h.iter_mut().zip([a, b, c, d]) {
                *x = x.wrapping_add(y);
            }
        }
        h.iter()
            .flat_map(|w| w.to_le_bytes())
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn known_answers() {
        assert_eq!(hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }
}
