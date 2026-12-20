//! WebCodecs (webcodecs.js): the codecs are media jobs (the decoders and
//! encoders run in the media process, never in the renderer, see
//! `rustomium_media::jobs`); pictures and samples are bytes in the realm,
//! converted here (pixel formats, scaling) where the page asks for it.
//!
//! <https://w3c.github.io/webcodecs/>

use oxide_js::vm::object::ObjectKind;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_media::jobs::{CodecConfig, CodecKind, JobCommand};

/// The WebCodecs prelude.
pub const WEBCODECS_PRELUDE: &str = include_str!("webcodecs.js");

/// The globals the prelude defines.
pub const GLOBALS: &[&str] = &[
    "VideoColorSpace",
    "EncodedVideoChunk",
    "EncodedAudioChunk",
    "AudioData",
    "VideoFrame",
    "VideoDecoder",
    "AudioDecoder",
    "VideoEncoder",
    "AudioEncoder",
    "ImageDecoder",
    "ImageTrack",
    "ImageTrackList",
];

/// The realm hook the codec jobs' events call.
const HOOK: &str = "webcodecs:codec";

/// Largest picture side handled.
const MAX_SIDE: u32 = 16384;

fn num(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> JsResult<f64> {
    vm.to_number(&c.arg(i))
}

fn int(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> JsResult<i64> {
    let v = num(vm, c, i)?;
    Ok(if v.is_finite() {
        v.clamp(-9.0e15, 9.0e15) as i64
    } else {
        0
    })
}

fn dim(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> JsResult<u32> {
    let v = num(vm, c, i)?;
    Ok(if v.is_finite() {
        v.clamp(0.0, f64::from(MAX_SIDE)) as u32
    } else {
        0
    })
}

/// The bytes of an `ArrayBuffer` from `offset` on (`len`: that many, else
/// the rest).
fn buffer(vm: &Vm, v: &Value, offset: usize, len: Option<usize>) -> Option<Vec<u8>> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::ArrayBuffer(b) => {
            let bytes = b.bytes.get()?;
            let end = match len {
                Some(n) => offset.checked_add(n)?,
                None => bytes.len(),
            };
            bytes.get(offset..end).map(<[u8]>::to_vec)
        }
        _ => None,
    }
}

// ------------------------------------------------------------ codecs

/// `N.codecCaps()` → JSON of what this build and system decode and encode.
fn n_codec_caps(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let c = rustomium_media::jobs::codec_caps();
    let json = format!(
        "{{\"vpx\":{},\"av1\":{},\"h264\":{},\"hevc\":{},\"aac\":{},\"opus\":{},\"vpxEncode\":{},\"h264Encode\":{},\"opusEncode\":{}}}",
        c.vpx, c.av1, c.h264, c.hevc, c.aac, c.opus, c.vpx_encode, c.h264_encode, c.opus_encode
    );
    Ok(Value::str(&json))
}

/// `N.jobStart()` → the id of a new codec job (0: none available).
fn n_job_start(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(
        crate::mediajobs::start(vm, HOOK, false).map_or(0.0, |j| j as f64),
    ))
}

/// `N.jobClose(job)`.
fn n_job_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    crate::mediajobs::close(vm, job);
    Ok(Value::Undefined)
}

/// `N.jobHook(fn)`: the realm's codec events hook, called with
/// `(job, kind, ...)`.
fn n_job_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    crate::mediajobs::set_hook(vm, HOOK, c.arg(0));
    Ok(Value::Undefined)
}

/// `N.codecConfigure(job, json, description)`: `json` is `{kind, codec,
/// width, height, rate, channels, bitrate, framerate, annexb}`;
/// `description` an `ArrayBuffer` or `null`.
fn n_codec_configure(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let json = vm.to_string(&c.arg(1))?.to_rust_string();
    let description = buffer(vm, &c.arg(2), 0, None).unwrap_or_default();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else {
        return Ok(Value::Undefined);
    };
    let u = |k: &str| -> u32 {
        v.get(k)
            .and_then(serde_json::Value::as_f64)
            .map_or(0, |f| f.clamp(0.0, f64::from(u32::MAX)) as u32)
    };
    let flag = |k: &str| v.get(k).and_then(serde_json::Value::as_bool) == Some(true);
    let kind = match v.get("kind").and_then(|k| k.as_str()) {
        Some("video-decoder") => CodecKind::VideoDecoder,
        Some("audio-decoder") => CodecKind::AudioDecoder,
        Some("video-encoder") => CodecKind::VideoEncoder,
        Some("audio-encoder") => CodecKind::AudioEncoder,
        _ => return Ok(Value::Undefined),
    };
    let config = CodecConfig {
        kind,
        codec: v
            .get("codec")
            .and_then(|k| k.as_str())
            .unwrap_or_default()
            .chars()
            .take(32)
            .collect(),
        description,
        width: u("width").min(MAX_SIDE),
        height: u("height").min(MAX_SIDE),
        rate: u("rate"),
        channels: u("channels"),
        bitrate: u("bitrate"),
        framerate: v
            .get("framerate")
            .and_then(serde_json::Value::as_f64)
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(30.0),
        annexb: flag("annexb"),
        frame_us: u("frameUs").min(120_000),
        fec: flag("fec"),
        dtx: flag("dtx"),
        constant: flag("constant"),
    };
    crate::mediajobs::command(vm, job, JobCommand::Codec(config));
    Ok(Value::Undefined)
}

/// `N.codecDecode(job, buffer, offset, length, key, timestamp, duration)`.
fn n_codec_decode(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let offset = num(vm, c, 2)?.max(0.0) as usize;
    let len = num(vm, c, 3)?.max(0.0) as usize;
    let key = c.arg(4).to_boolean();
    let timestamp = int(vm, c, 5)?;
    let duration = int(vm, c, 6)?;
    let data = buffer(vm, &c.arg(1), offset, Some(len)).unwrap_or_default();
    crate::mediajobs::expect(vm, job);
    crate::mediajobs::command(
        vm,
        job,
        JobCommand::Decode {
            data,
            key,
            timestamp,
            duration,
        },
    );
    Ok(Value::Undefined)
}

/// `N.codecFlush(job, id)`.
fn n_codec_flush(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let id = num(vm, c, 1)?.max(0.0) as u64;
    crate::mediajobs::expect(vm, job);
    crate::mediajobs::command(vm, job, JobCommand::Flush { id });
    Ok(Value::Undefined)
}

/// `N.codecEncodeVideo(job, i420, width, height, timestamp, duration,
/// keyFrame)`.
fn n_codec_encode_video(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let width = dim(vm, c, 2)?;
    let height = dim(vm, c, 3)?;
    let timestamp = int(vm, c, 4)?;
    let duration = int(vm, c, 5)?;
    let key = c.arg(6).to_boolean();
    let data = buffer(vm, &c.arg(1), 0, None).unwrap_or_default();
    crate::mediajobs::expect(vm, job);
    crate::mediajobs::command(
        vm,
        job,
        JobCommand::EncodeVideo {
            data,
            width,
            height,
            timestamp,
            duration,
            key,
        },
    );
    Ok(Value::Undefined)
}

/// `N.codecEncodeAudio(job, f32Interleaved, timestamp)`.
fn n_codec_encode_audio(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let job = num(vm, c, 0)? as u64;
    let timestamp = int(vm, c, 2)?;
    let bytes = buffer(vm, &c.arg(1), 0, None).unwrap_or_default();
    let samples: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    crate::mediajobs::expect(vm, job);
    crate::mediajobs::command(vm, job, JobCommand::EncodeAudio { samples, timestamp });
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ pixels

/// A pixel format of a frame's bytes (planes tightly packed one after
/// another, as webcodecs.js keeps them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// Planar YUV: chroma subsampling (x, y), bytes per sample, alpha
    /// plane, bit depth.
    Planar {
        sx: usize,
        sy: usize,
        bytes: usize,
        alpha: bool,
        bits: u32,
    },
    /// Y plane then interleaved UV (4:2:0).
    Nv12,
    /// Packed 8-bit RGB with alpha or padding: `bgr` order.
    Packed { bgr: bool, alpha: bool },
}

fn layout_of(format: &str) -> Option<Layout> {
    Some(match format {
        "NV12" => Layout::Nv12,
        "RGBA" => Layout::Packed {
            bgr: false,
            alpha: true,
        },
        "RGBX" => Layout::Packed {
            bgr: false,
            alpha: false,
        },
        "BGRA" => Layout::Packed {
            bgr: true,
            alpha: true,
        },
        "BGRX" => Layout::Packed {
            bgr: true,
            alpha: false,
        },
        _ => {
            let (sx, sy) = match format.get(..4)? {
                "I420" => (2, 2),
                "I422" => (2, 1),
                "I444" => (1, 1),
                _ => return None,
            };
            let rest = &format[4..];
            let (alpha, rest) = match rest.strip_prefix('A') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            let bits = match rest {
                "" => 8,
                "P10" => 10,
                "P12" => 12,
                _ => return None,
            };
            Layout::Planar {
                sx,
                sy,
                bytes: if bits == 8 { 1 } else { 2 },
                alpha,
                bits,
            }
        }
    })
}

/// YUV → RGB coefficients of a matrix name: (Kr, Kb), or `None` for
/// `rgb` (identity: G, B, R in the Y, U, V planes).
fn coefficients(matrix: &str) -> Option<(f32, f32)> {
    match matrix {
        "rgb" => None,
        "bt470bg" | "smpte170m" => Some((0.299, 0.114)),
        "bt2020-ncl" => Some((0.2627, 0.0593)),
        _ => Some((0.2126, 0.0722)),
    }
}

/// Reads frames' pixels as RGBA.
struct Reader<'a> {
    data: &'a [u8],
    layout: Layout,
    w: usize,
    h: usize,
    coeff: Option<(f32, f32)>,
    full: bool,
}

impl Reader<'_> {
    fn sample(&self, offset: usize, bytes: usize) -> u32 {
        if bytes == 1 {
            u32::from(self.data.get(offset).copied().unwrap_or(0))
        } else {
            let lo = self.data.get(offset).copied().unwrap_or(0);
            let hi = self.data.get(offset + 1).copied().unwrap_or(0);
            u32::from(u16::from_le_bytes([lo, hi]))
        }
    }

    /// The RGBA (unpremultiplied) of pixel (x, y) of the coded picture.
    fn rgba(&self, x: usize, y: usize) -> [u8; 4] {
        let (w, h) = (self.w, self.h);
        let (yv, u, v, a, bits) = match self.layout {
            Layout::Packed { bgr, alpha } => {
                let i = (y * w + x) * 4;
                let p = self.data.get(i..i + 4).unwrap_or(&[0, 0, 0, 255]);
                let a = if alpha { p[3] } else { 255 };
                return if bgr {
                    [p[2], p[1], p[0], a]
                } else {
                    [p[0], p[1], p[2], a]
                };
            }
            Layout::Nv12 => {
                let cw = w.div_ceil(2);
                let yv = self.sample(y * w + x, 1);
                let base = w * h + ((y / 2) * cw + x / 2) * 2;
                (yv, self.sample(base, 1), self.sample(base + 1, 1), 255, 8)
            }
            Layout::Planar {
                sx,
                sy,
                bytes,
                alpha,
                bits,
            } => {
                let (cw, ch) = (w.div_ceil(sx), h.div_ceil(sy));
                let y_size = w * h * bytes;
                let c_size = cw * ch * bytes;
                let yv = self.sample((y * w + x) * bytes, bytes);
                let ci = ((y / sy) * cw + x / sx) * bytes;
                let u = self.sample(y_size + ci, bytes);
                let v = self.sample(y_size + c_size + ci, bytes);
                let a = if alpha {
                    let av = self.sample(y_size + 2 * c_size + (y * w + x) * bytes, bytes);
                    (av >> (bits - 8)).min(255)
                } else {
                    255
                };
                (yv, u, v, a, bits)
            }
        };
        let max = ((1u32 << bits) - 1) as f32;
        let scale = (1u32 << (bits - 8)) as f32;
        let (yf, uf, vf) = if self.full {
            let mid = (1u32 << (bits - 1)) as f32;
            (
                yv as f32 / max,
                (u as f32 - mid) / max,
                (v as f32 - mid) / max,
            )
        } else {
            (
                (yv as f32 - 16.0 * scale) / (219.0 * scale),
                (u as f32 - 128.0 * scale) / (224.0 * scale),
                (v as f32 - 128.0 * scale) / (224.0 * scale),
            )
        };
        let (r, g, b) = match self.coeff {
            None => {
                // Identity: Y = G, U = B, V = R (full-range values).
                let n = |s: u32| s as f32 / max;
                (n(v), n(yv), n(u))
            }
            Some((kr, kb)) => {
                let kg = 1.0 - kr - kb;
                let r = yf + 2.0 * (1.0 - kr) * vf;
                let b = yf + 2.0 * (1.0 - kb) * uf;
                let g = (yf - kr * r - kb * b) / kg;
                (r, g, b)
            }
        };
        let q = |f: f32| (f * 255.0).round().clamp(0.0, 255.0) as u8;
        [q(r), q(g), q(b), a.min(255) as u8]
    }
}

/// The bytes a `w`×`h` frame of `layout` takes.
fn frame_size(layout: Layout, w: usize, h: usize) -> usize {
    match layout {
        Layout::Packed { .. } => w * h * 4,
        Layout::Nv12 => w * h + w.div_ceil(2) * h.div_ceil(2) * 2,
        Layout::Planar {
            sx,
            sy,
            bytes,
            alpha,
            ..
        } => {
            let c = w.div_ceil(sx) * h.div_ceil(sy) * bytes;
            w * h * bytes * (1 + usize::from(alpha)) + 2 * c
        }
    }
}

/// The arguments shared by [`n_convert_frame`] and [`n_frame_to_i420`]:
/// `(buffer, offset, format, codedW, codedH, x, y, w, h, matrix,
/// fullRange)`. Returns the frame's bytes, the reader settings and the
/// visible rect.
type Source = (
    Vec<u8>,
    Layout,
    (usize, usize),
    (usize, usize, usize, usize),
    Option<(f32, f32)>,
    bool,
);

fn source(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Option<Source>> {
    let offset = num(vm, c, 1)?.max(0.0) as usize;
    let format = vm.to_string(&c.arg(2))?.to_rust_string();
    let cw = dim(vm, c, 3)? as usize;
    let ch = dim(vm, c, 4)? as usize;
    let x = dim(vm, c, 5)? as usize;
    let y = dim(vm, c, 6)? as usize;
    let w = dim(vm, c, 7)? as usize;
    let h = dim(vm, c, 8)? as usize;
    let matrix = vm.to_string(&c.arg(9))?.to_rust_string();
    let full = c.arg(10).to_boolean();
    let Some(layout) = layout_of(&format) else {
        return Ok(None);
    };
    if cw == 0 || ch == 0 || w == 0 || h == 0 || x + w > cw || y + h > ch {
        return Ok(None);
    }
    let Some(data) = buffer(vm, &c.arg(0), offset, Some(frame_size(layout, cw, ch))) else {
        return Ok(None);
    };
    Ok(Some((
        data,
        layout,
        (cw, ch),
        (x, y, w, h),
        coefficients(&matrix),
        full,
    )))
}

/// The visible rect of a frame as RGBA at `dw`×`dh` (nearest sample).
fn to_rgba(s: &Source, (dw, dh): (usize, usize)) -> Vec<u8> {
    let (data, layout, (cw, ch), (x0, y0, w, h), coeff, full) = s;
    let r = Reader {
        data,
        layout: *layout,
        w: *cw,
        h: *ch,
        coeff: *coeff,
        full: *full,
    };
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let sy = y0 + (y * h / dh).min(h - 1);
        for x in 0..dw {
            let sx = x0 + (x * w / dw).min(w - 1);
            out.extend_from_slice(&r.rgba(sx, sy));
        }
    }
    out
}

/// `N.convertFrame(buffer, offset, format, codedW, codedH, x, y, w, h,
/// matrix, fullRange, outFormat, dw, dh)` → `ArrayBuffer` of the visible
/// rect as `RGBA`/`RGBX`/`BGRA`/`BGRX` at `dw`×`dh`.
fn n_convert_frame(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let out_format = vm.to_string(&c.arg(11))?.to_rust_string();
    let dw = dim(vm, c, 12)? as usize;
    let dh = dim(vm, c, 13)? as usize;
    let Some(s) = source(vm, c)? else {
        return Ok(Value::Null);
    };
    if dw == 0 || dh == 0 {
        return Ok(Value::Null);
    }
    let mut px = to_rgba(&s, (dw, dh));
    let bgr = out_format.starts_with('B');
    let opaque = out_format.ends_with('X');
    for p in px.as_chunks_mut::<4>().0 {
        if bgr {
            p.swap(0, 2);
        }
        if opaque {
            p[3] = 255;
        }
    }
    Ok(crate::new_array_buffer(vm, px))
}

/// RGBA (`w`×`h`) → packed I420, BT.601 limited range (what the encoders
/// take); chroma planes of ⌈w/2⌉×⌈h/2⌉.
fn rgba_to_i420(px: &[u8], w: usize, h: usize) -> Vec<u8> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = vec![0u8; w * h + 2 * cw * ch];
    let at = |x: usize, y: usize| -> (i32, i32, i32) {
        let i = (y.min(h - 1) * w + x.min(w - 1)) * 4;
        match px.get(i..i + 3) {
            Some(p) => (i32::from(p[0]), i32::from(p[1]), i32::from(p[2])),
            None => (0, 0, 0),
        }
    };
    let (luma, chroma) = out.split_at_mut(w * h);
    let (u_plane, v_plane) = chroma.split_at_mut(cw * ch);
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = at(x, y);
            luma[y * w + x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
        }
    }
    for y in 0..ch {
        for x in 0..cw {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = at(2 * x + dx, 2 * y + dy);
                r += p.0;
                g += p.1;
                b += p.2;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            u_plane[y * cw + x] =
                (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v_plane[y * cw + x] =
                (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
    out
}

/// `N.frameToI420(buffer, offset, format, codedW, codedH, x, y, w, h,
/// matrix, fullRange, dw, dh)` → `ArrayBuffer` of packed I420 at
/// `dw`×`dh` (an 8-bit I420 frame of that size is passed as is).
fn n_frame_to_i420(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let dw = dim(vm, c, 11)? as usize;
    let dh = dim(vm, c, 12)? as usize;
    let Some(s) = source(vm, c)? else {
        return Ok(Value::Null);
    };
    if dw == 0 || dh == 0 {
        return Ok(Value::Null);
    }
    let plain_i420 = matches!(
        s.1,
        Layout::Planar {
            sx: 2,
            sy: 2,
            bytes: 1,
            alpha: false,
            ..
        }
    );
    if plain_i420 && s.2 == (dw, dh) && s.3 == (0, 0, dw, dh) {
        let mut data = s.0;
        data.truncate(dw * dh + 2 * dw.div_ceil(2) * dh.div_ceil(2));
        return Ok(crate::new_array_buffer(vm, data));
    }
    let px = to_rgba(&s, (dw, dh));
    let out = rgba_to_i420(&px, dw, dh);
    Ok(crate::new_array_buffer(vm, out))
}

// ------------------------------------------------------------ images

/// `N.imageInfo(buffer, offset, length)` → `[frames, animated,
/// repetitions]`, or `null` when the bytes are not a decodable image.
fn n_image_info(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let offset = num(vm, c, 1)?.max(0.0) as usize;
    let len = num(vm, c, 2)?.max(0.0) as usize;
    let Some(bytes) = buffer(vm, &c.arg(0), offset, Some(len)) else {
        return Ok(Value::Null);
    };
    if crate::canvas::decode_rgba(&bytes).is_none() {
        return Ok(Value::Null);
    }
    // The renderer's decoders give the first picture of an animation.
    Ok(Value::Object(vm.new_array(vec![
        Value::Number(1.0),
        Value::Bool(false),
        Value::Number(0.0),
        Value::Number(f64::from(exif_orientation(&bytes))),
    ])))
}

/// The EXIF orientation (1–8) of a JPEG, 1 when it has none.
fn exif_orientation(b: &[u8]) -> u8 {
    if !b.starts_with(&[0xFF, 0xD8]) {
        return 1;
    }
    let mut i = 2;
    while i + 4 <= b.len() && b[i] == 0xFF {
        let marker = b[i + 1];
        let len = usize::from(u16::from_be_bytes([b[i + 2], b[i + 3]]));
        if marker == 0xDA || len < 2 {
            break;
        }
        let seg = b.get(i + 4..i + 2 + len).unwrap_or(&[]);
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return tiff_orientation(&seg[6..]).unwrap_or(1);
        }
        i += 2 + len;
    }
    1
}

/// The orientation tag (0x0112) of IFD0 of a TIFF header.
fn tiff_orientation(t: &[u8]) -> Option<u8> {
    let le = match t.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let v = [*t.get(o)?, *t.get(o + 1)?];
        Some(if le {
            u16::from_le_bytes(v)
        } else {
            u16::from_be_bytes(v)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let v = [*t.get(o)?, *t.get(o + 1)?, *t.get(o + 2)?, *t.get(o + 3)?];
        Some(if le {
            u32::from_le_bytes(v)
        } else {
            u32::from_be_bytes(v)
        })
    };
    let ifd = u32_at(4)? as usize;
    let n = usize::from(u16_at(ifd)?);
    (0..n.min(256)).find_map(|k| {
        let e = ifd + 2 + k * 12;
        (u16_at(e)? == 0x0112)
            .then(|| u16_at(e + 8))
            .flatten()
            .and_then(|v| u8::try_from(v).ok())
            .filter(|v| (1..=8).contains(v))
    })
}

/// `N.imageFrame(buffer, offset, length, index, dw, dh)` → `[ArrayBuffer
/// (RGBA), w, h, timestamp, duration]`, or `null`.
fn n_image_frame(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let offset = num(vm, c, 1)?.max(0.0) as usize;
    let len = num(vm, c, 2)?.max(0.0) as usize;
    let index = num(vm, c, 3)?;
    let dw = dim(vm, c, 4)? as usize;
    let dh = dim(vm, c, 5)? as usize;
    if index != 0.0 {
        return Ok(Value::Null);
    }
    let Some(bytes) = buffer(vm, &c.arg(0), offset, Some(len)) else {
        return Ok(Value::Null);
    };
    let Some((px, w, h)) = crate::canvas::decode_rgba(&bytes) else {
        return Ok(Value::Null);
    };
    let (w, h) = (w as usize, h as usize);
    let (px, w, h) = if dw > 0 && dh > 0 && (dw, dh) != (w, h) {
        let mut out = Vec::with_capacity(dw * dh * 4);
        for y in 0..dh {
            let sy = (y * h / dh).min(h - 1);
            for x in 0..dw {
                let sx = (x * w / dw).min(w - 1);
                let i = (sy * w + sx) * 4;
                out.extend_from_slice(&px[i..i + 4]);
            }
        }
        (out, dw, dh)
    } else {
        (px, w, h)
    };
    let buf = crate::new_array_buffer(vm, px);
    Ok(Value::Object(vm.new_array(vec![
        buf,
        Value::Number(w as f64),
        Value::Number(h as f64),
        Value::Number(0.0),
        Value::Number(0.0),
    ])))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("codecCaps", 0, n_codec_caps),
    ("jobStart", 0, n_job_start),
    ("jobClose", 1, n_job_close),
    ("jobHook", 1, n_job_hook),
    ("codecConfigure", 3, n_codec_configure),
    ("codecDecode", 7, n_codec_decode),
    ("codecFlush", 2, n_codec_flush),
    ("codecEncodeVideo", 7, n_codec_encode_video),
    ("codecEncodeAudio", 3, n_codec_encode_audio),
    ("convertFrame", 14, n_convert_frame),
    ("frameToI420", 13, n_frame_to_i420),
    ("imageInfo", 3, n_image_info),
    ("imageFrame", 6, n_image_frame),
];

/// Runs [`WEBCODECS_PRELUDE`] in the current (window or dedicated worker)
/// realm.
pub(crate) fn install_webcodecs_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:webcodecs", WEBCODECS_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_parse() {
        assert_eq!(
            layout_of("I420AP10"),
            Some(Layout::Planar {
                sx: 2,
                sy: 2,
                bytes: 2,
                alpha: true,
                bits: 10
            })
        );
        assert_eq!(
            layout_of("I444"),
            Some(Layout::Planar {
                sx: 1,
                sy: 1,
                bytes: 1,
                alpha: false,
                bits: 8
            })
        );
        assert_eq!(layout_of("XYZ"), None);
        assert_eq!(frame_size(Layout::Nv12, 4, 2), 12);
        assert_eq!(frame_size(layout_of("I420").unwrap(), 4, 2), 12);
    }

    #[test]
    fn yuv_to_rgb() {
        // Limited-range BT.709 white and black.
        let data = [235u8, 16, 128, 128];
        let s: Source = (
            [235, 235, 16, 16, 128, 128].to_vec(),
            layout_of("I420").unwrap(),
            (2, 2),
            (0, 0, 2, 2),
            coefficients("bt709"),
            false,
        );
        let _ = data;
        let px = to_rgba(&s, (2, 2));
        assert_eq!(&px[..4], &[255, 255, 255, 255]);
        assert_eq!(&px[8..12], &[0, 0, 0, 255]);
        // And back.
        let i420 = rgba_to_i420(&px, 2, 2);
        assert_eq!(i420.len(), 6);
        assert_eq!(i420[0], 235);
    }
}
