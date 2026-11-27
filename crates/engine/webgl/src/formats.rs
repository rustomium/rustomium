//! Texture format resolution and pixel conversion (WebGL `texImage2D`
//! formats/types → storage formats; `readPixels` packing).

#![allow(
    clippy::too_many_arguments,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::needless_range_loop,
    clippy::manual_checked_ops
)]

use crate::gl::*;
use crate::protocol::TexFormat;

/// What a `(internalformat, format, type)` triple stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub storage: TexFormat,
    /// Unsized base format or sized internal format reported back.
    pub internal: u32,
    pub format: u32,
    pub ty: u32,
}

/// Bytes per pixel of client data in `format`/`ty`.
pub fn client_bpp(format: u32, ty: u32) -> Option<u32> {
    let comps = match format {
        ALPHA | LUMINANCE | RED | RED_INTEGER | DEPTH_COMPONENT => 1,
        LUMINANCE_ALPHA | RG | RG_INTEGER | DEPTH_STENCIL => 2,
        RGB | RGB_INTEGER | SRGB_EXT => 3,
        RGBA | RGBA_INTEGER | SRGB_ALPHA_EXT => 4,
        _ => return None,
    };
    Some(match ty {
        UNSIGNED_BYTE | BYTE => comps,
        UNSIGNED_SHORT | SHORT | HALF_FLOAT | HALF_FLOAT_OES => comps * 2,
        UNSIGNED_INT | INT | FLOAT => comps * 4,
        UNSIGNED_SHORT_5_6_5 | UNSIGNED_SHORT_4_4_4_4 | UNSIGNED_SHORT_5_5_5_1 => 2,
        UNSIGNED_INT_2_10_10_10_REV
        | UNSIGNED_INT_10F_11F_11F_REV
        | UNSIGNED_INT_5_9_9_9_REV
        | UNSIGNED_INT_24_8 => 4,
        FLOAT_32_UNSIGNED_INT_24_8_REV => 8,
        _ => return None,
    })
}

/// Resolves a texture specification. `webgl2` enables sized formats.
pub fn resolve(internal: u32, format: u32, ty: u32, webgl2: bool) -> Option<Resolved> {
    let r = |storage| {
        Some(Resolved {
            storage,
            internal,
            format,
            ty,
        })
    };
    // Unsized (WebGL 1 style): internalformat == format.
    if internal == format {
        return match (format, ty) {
            (RGBA | RGB | LUMINANCE | ALPHA | LUMINANCE_ALPHA, UNSIGNED_BYTE) => {
                r(TexFormat::Rgba8)
            }
            (RGBA, UNSIGNED_SHORT_4_4_4_4 | UNSIGNED_SHORT_5_5_5_1)
            | (RGB, UNSIGNED_SHORT_5_6_5) => r(TexFormat::Rgba8),
            (RGBA | RGB | LUMINANCE | ALPHA | LUMINANCE_ALPHA, FLOAT) => r(TexFormat::Rgba32F),
            (RGBA | RGB | LUMINANCE | ALPHA | LUMINANCE_ALPHA, HALF_FLOAT_OES | HALF_FLOAT) => {
                r(TexFormat::Rgba16F)
            }
            (SRGB_EXT | SRGB_ALPHA_EXT, UNSIGNED_BYTE) => r(TexFormat::Rgba8Srgb),
            (DEPTH_COMPONENT, UNSIGNED_SHORT) => r(TexFormat::Depth16),
            (DEPTH_COMPONENT, UNSIGNED_INT) => r(TexFormat::Depth24),
            (DEPTH_STENCIL, UNSIGNED_INT_24_8) => r(TexFormat::Depth24Stencil8),
            _ => None,
        };
    }
    if !webgl2 {
        return None;
    }
    let ok = |f: u32, ts: &[u32]| format == f && ts.contains(&ty);
    match internal {
        R8 if ok(RED, &[UNSIGNED_BYTE]) => r(TexFormat::R8),
        RG8 if ok(RG, &[UNSIGNED_BYTE]) => r(TexFormat::Rg8),
        RGB8 if ok(RGB, &[UNSIGNED_BYTE]) => r(TexFormat::Rgba8),
        RGBA8 if ok(RGBA, &[UNSIGNED_BYTE]) => r(TexFormat::Rgba8),
        SRGB8 if ok(RGB, &[UNSIGNED_BYTE]) => r(TexFormat::Rgba8Srgb),
        SRGB8_ALPHA8 if ok(RGBA, &[UNSIGNED_BYTE]) => r(TexFormat::Rgba8Srgb),
        RGB565 if ok(RGB, &[UNSIGNED_BYTE, UNSIGNED_SHORT_5_6_5]) => r(TexFormat::Rgba8),
        RGBA4 if ok(RGBA, &[UNSIGNED_BYTE, UNSIGNED_SHORT_4_4_4_4]) => r(TexFormat::Rgba8),
        RGB5_A1 if ok(RGBA, &[UNSIGNED_BYTE, UNSIGNED_SHORT_5_5_5_1]) => r(TexFormat::Rgba8),
        RGB10_A2 if ok(RGBA, &[UNSIGNED_INT_2_10_10_10_REV]) => r(TexFormat::Rgb10a2),
        R16F if ok(RED, &[HALF_FLOAT, FLOAT]) => r(TexFormat::R16F),
        RG16F if ok(RG, &[HALF_FLOAT, FLOAT]) => r(TexFormat::Rg16F),
        RGB16F if ok(RGB, &[HALF_FLOAT, FLOAT]) => r(TexFormat::Rgba16F),
        RGBA16F if ok(RGBA, &[HALF_FLOAT, FLOAT]) => r(TexFormat::Rgba16F),
        R32F if ok(RED, &[FLOAT]) => r(TexFormat::R32F),
        RG32F if ok(RG, &[FLOAT]) => r(TexFormat::Rg32F),
        RGB32F if ok(RGB, &[FLOAT]) => r(TexFormat::Rgba32F),
        RGBA32F if ok(RGBA, &[FLOAT]) => r(TexFormat::Rgba32F),
        R11F_G11F_B10F if ok(RGB, &[UNSIGNED_INT_10F_11F_11F_REV, HALF_FLOAT, FLOAT]) => {
            r(TexFormat::Rgba16F)
        }
        RGB9_E5 if ok(RGB, &[UNSIGNED_INT_5_9_9_9_REV, HALF_FLOAT, FLOAT]) => r(TexFormat::Rgba16F),
        R8UI if ok(RED_INTEGER, &[UNSIGNED_BYTE]) => r(TexFormat::R8U),
        R8I if ok(RED_INTEGER, &[BYTE]) => r(TexFormat::R8I),
        R16UI if ok(RED_INTEGER, &[UNSIGNED_SHORT]) => r(TexFormat::R16U),
        R16I if ok(RED_INTEGER, &[SHORT]) => r(TexFormat::R16I),
        R32UI if ok(RED_INTEGER, &[UNSIGNED_INT]) => r(TexFormat::R32U),
        R32I if ok(RED_INTEGER, &[INT]) => r(TexFormat::R32I),
        RG8UI if ok(RG_INTEGER, &[UNSIGNED_BYTE]) => r(TexFormat::Rg8U),
        RG8I if ok(RG_INTEGER, &[BYTE]) => r(TexFormat::Rg8I),
        RG16UI if ok(RG_INTEGER, &[UNSIGNED_SHORT]) => r(TexFormat::Rg16U),
        RG16I if ok(RG_INTEGER, &[SHORT]) => r(TexFormat::Rg16I),
        RG32UI if ok(RG_INTEGER, &[UNSIGNED_INT]) => r(TexFormat::Rg32U),
        RG32I if ok(RG_INTEGER, &[INT]) => r(TexFormat::Rg32I),
        RGBA8UI if ok(RGBA_INTEGER, &[UNSIGNED_BYTE]) => r(TexFormat::Rgba8U),
        RGBA8I if ok(RGBA_INTEGER, &[BYTE]) => r(TexFormat::Rgba8I),
        RGBA16UI if ok(RGBA_INTEGER, &[UNSIGNED_SHORT]) => r(TexFormat::Rgba16U),
        RGBA16I if ok(RGBA_INTEGER, &[SHORT]) => r(TexFormat::Rgba16I),
        RGBA32UI if ok(RGBA_INTEGER, &[UNSIGNED_INT]) => r(TexFormat::Rgba32U),
        RGBA32I if ok(RGBA_INTEGER, &[INT]) => r(TexFormat::Rgba32I),
        DEPTH_COMPONENT16 if ok(DEPTH_COMPONENT, &[UNSIGNED_SHORT, UNSIGNED_INT]) => {
            r(TexFormat::Depth16)
        }
        DEPTH_COMPONENT24 if ok(DEPTH_COMPONENT, &[UNSIGNED_INT]) => r(TexFormat::Depth24),
        DEPTH_COMPONENT32F if ok(DEPTH_COMPONENT, &[FLOAT]) => r(TexFormat::Depth32F),
        DEPTH24_STENCIL8 if ok(DEPTH_STENCIL, &[UNSIGNED_INT_24_8]) => {
            r(TexFormat::Depth24Stencil8)
        }
        DEPTH32F_STENCIL8 if ok(DEPTH_STENCIL, &[FLOAT_32_UNSIGNED_INT_24_8_REV]) => {
            r(TexFormat::Depth32FStencil8)
        }
        _ => None,
    }
}

/// Storage format of a `texStorage*`/`renderbufferStorage` sized format.
pub fn sized_storage(internal: u32) -> Option<(TexFormat, u32, u32)> {
    // (storage, default format, default type)
    Some(match internal {
        R8 => (TexFormat::R8, RED, UNSIGNED_BYTE),
        RG8 => (TexFormat::Rg8, RG, UNSIGNED_BYTE),
        RGB8 | RGB565 => (TexFormat::Rgba8, RGB, UNSIGNED_BYTE),
        RGBA8 | RGBA4 | RGB5_A1 => (TexFormat::Rgba8, RGBA, UNSIGNED_BYTE),
        SRGB8 => (TexFormat::Rgba8Srgb, RGB, UNSIGNED_BYTE),
        SRGB8_ALPHA8 => (TexFormat::Rgba8Srgb, RGBA, UNSIGNED_BYTE),
        RGB10_A2 => (TexFormat::Rgb10a2, RGBA, UNSIGNED_INT_2_10_10_10_REV),
        R16F => (TexFormat::R16F, RED, HALF_FLOAT),
        RG16F => (TexFormat::Rg16F, RG, HALF_FLOAT),
        RGB16F | R11F_G11F_B10F | RGB9_E5 => (TexFormat::Rgba16F, RGB, HALF_FLOAT),
        RGBA16F => (TexFormat::Rgba16F, RGBA, HALF_FLOAT),
        R32F => (TexFormat::R32F, RED, FLOAT),
        RG32F => (TexFormat::Rg32F, RG, FLOAT),
        RGB32F => (TexFormat::Rgba32F, RGB, FLOAT),
        RGBA32F => (TexFormat::Rgba32F, RGBA, FLOAT),
        R8UI => (TexFormat::R8U, RED_INTEGER, UNSIGNED_BYTE),
        R8I => (TexFormat::R8I, RED_INTEGER, BYTE),
        R16UI => (TexFormat::R16U, RED_INTEGER, UNSIGNED_SHORT),
        R16I => (TexFormat::R16I, RED_INTEGER, SHORT),
        R32UI => (TexFormat::R32U, RED_INTEGER, UNSIGNED_INT),
        R32I => (TexFormat::R32I, RED_INTEGER, INT),
        RG8UI => (TexFormat::Rg8U, RG_INTEGER, UNSIGNED_BYTE),
        RG8I => (TexFormat::Rg8I, RG_INTEGER, BYTE),
        RG16UI => (TexFormat::Rg16U, RG_INTEGER, UNSIGNED_SHORT),
        RG16I => (TexFormat::Rg16I, RG_INTEGER, SHORT),
        RG32UI => (TexFormat::Rg32U, RG_INTEGER, UNSIGNED_INT),
        RG32I => (TexFormat::Rg32I, RG_INTEGER, INT),
        RGBA8UI => (TexFormat::Rgba8U, RGBA_INTEGER, UNSIGNED_BYTE),
        RGBA8I => (TexFormat::Rgba8I, RGBA_INTEGER, BYTE),
        RGBA16UI => (TexFormat::Rgba16U, RGBA_INTEGER, UNSIGNED_SHORT),
        RGBA16I => (TexFormat::Rgba16I, RGBA_INTEGER, SHORT),
        RGBA32UI => (TexFormat::Rgba32U, RGBA_INTEGER, UNSIGNED_INT),
        RGBA32I => (TexFormat::Rgba32I, RGBA_INTEGER, INT),
        DEPTH_COMPONENT16 => (TexFormat::Depth16, DEPTH_COMPONENT, UNSIGNED_SHORT),
        DEPTH_COMPONENT24 => (TexFormat::Depth24, DEPTH_COMPONENT, UNSIGNED_INT),
        DEPTH_COMPONENT32F => (TexFormat::Depth32F, DEPTH_COMPONENT, FLOAT),
        DEPTH24_STENCIL8 | DEPTH_STENCIL => {
            (TexFormat::Depth24Stencil8, DEPTH_STENCIL, UNSIGNED_INT_24_8)
        }
        DEPTH32F_STENCIL8 => (
            TexFormat::Depth32FStencil8,
            DEPTH_STENCIL,
            FLOAT_32_UNSIGNED_INT_24_8_REV,
        ),
        STENCIL_INDEX8 => (TexFormat::Depth24Stencil8, DEPTH_STENCIL, UNSIGNED_INT_24_8),
        _ => return None,
    })
}

/// IEEE half → f32.
pub fn f16_to_f32(h: u16) -> f32 {
    let s = ((h >> 15) & 1) as u32;
    let e = ((h >> 10) & 0x1f) as u32;
    let m = (h & 0x3ff) as u32;
    let bits = if e == 0 {
        if m == 0 {
            s << 31
        } else {
            // Subnormal.
            let mut e = 127 - 15 + 1;
            let mut m = m;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            (s << 31) | ((e as u32) << 23) | ((m & 0x3ff) << 13)
        }
    } else if e == 31 {
        (s << 31) | 0x7f80_0000 | (m << 13)
    } else {
        (s << 31) | ((e + 127 - 15) << 23) | (m << 13)
    };
    f32::from_bits(bits)
}

/// f32 → IEEE half (round to nearest).
pub fn f32_to_f16(f: f32) -> u16 {
    let b = f.to_bits();
    let s = ((b >> 16) & 0x8000) as u16;
    let e = ((b >> 23) & 0xff) as i32;
    let m = b & 0x7f_ffff;
    if e == 255 {
        return s | 0x7c00 | if m != 0 { 0x200 } else { 0 };
    }
    let e2 = e - 127 + 15;
    if e2 >= 31 {
        return s | 0x7c00;
    }
    if e2 <= 0 {
        if e2 < -10 {
            return s;
        }
        let m = m | 0x80_0000;
        let shift = (14 - e2) as u32;
        let half = m >> shift;
        let round = (m >> (shift - 1)) & 1;
        return s | (half + round) as u16;
    }
    let half = ((e2 as u32) << 10) | (m >> 13);
    let round = (m >> 12) & 1;
    s | (half + round) as u16
}

/// Decodes one client pixel to RGBA floats (`f32`) or integers.
fn read_pixel(src: &[u8], format: u32, ty: u32) -> [f64; 4] {
    let comps = match format {
        ALPHA | LUMINANCE | RED | RED_INTEGER | DEPTH_COMPONENT => 1,
        LUMINANCE_ALPHA | RG | RG_INTEGER => 2,
        RGB | RGB_INTEGER | SRGB_EXT => 3,
        _ => 4,
    };
    let mut v = [0f64; 4];
    match ty {
        UNSIGNED_SHORT_5_6_5 => {
            let p = u16::from_le_bytes([src[0], src[1]]);
            return [
                ((p >> 11) & 31) as f64 / 31.0,
                ((p >> 5) & 63) as f64 / 63.0,
                (p & 31) as f64 / 31.0,
                1.0,
            ];
        }
        UNSIGNED_SHORT_4_4_4_4 => {
            let p = u16::from_le_bytes([src[0], src[1]]);
            return [
                ((p >> 12) & 15) as f64 / 15.0,
                ((p >> 8) & 15) as f64 / 15.0,
                ((p >> 4) & 15) as f64 / 15.0,
                (p & 15) as f64 / 15.0,
            ];
        }
        UNSIGNED_SHORT_5_5_5_1 => {
            let p = u16::from_le_bytes([src[0], src[1]]);
            return [
                ((p >> 11) & 31) as f64 / 31.0,
                ((p >> 6) & 31) as f64 / 31.0,
                ((p >> 1) & 31) as f64 / 31.0,
                (p & 1) as f64,
            ];
        }
        UNSIGNED_INT_2_10_10_10_REV => {
            let p = u32::from_le_bytes([src[0], src[1], src[2], src[3]]);
            return [
                (p & 1023) as f64 / 1023.0,
                ((p >> 10) & 1023) as f64 / 1023.0,
                ((p >> 20) & 1023) as f64 / 1023.0,
                (p >> 30) as f64 / 3.0,
            ];
        }
        _ => {}
    }
    let integer = matches!(
        format,
        RED_INTEGER | RG_INTEGER | RGB_INTEGER | RGBA_INTEGER
    );
    for (i, out) in v.iter_mut().enumerate().take(comps) {
        *out = match ty {
            UNSIGNED_BYTE => {
                let x = src[i] as f64;
                if integer { x } else { x / 255.0 }
            }
            BYTE => {
                let x = src[i] as i8 as f64;
                if integer { x } else { (x / 127.0).max(-1.0) }
            }
            UNSIGNED_SHORT => {
                let x = u16::from_le_bytes([src[2 * i], src[2 * i + 1]]) as f64;
                if integer { x } else { x / 65535.0 }
            }
            SHORT => i16::from_le_bytes([src[2 * i], src[2 * i + 1]]) as f64,
            UNSIGNED_INT => {
                let x = u32::from_le_bytes([
                    src[4 * i],
                    src[4 * i + 1],
                    src[4 * i + 2],
                    src[4 * i + 3],
                ]) as f64;
                if integer { x } else { x / u32::MAX as f64 }
            }
            INT => i32::from_le_bytes([src[4 * i], src[4 * i + 1], src[4 * i + 2], src[4 * i + 3]])
                as f64,
            FLOAT => {
                f32::from_le_bytes([src[4 * i], src[4 * i + 1], src[4 * i + 2], src[4 * i + 3]])
                    as f64
            }
            HALF_FLOAT | HALF_FLOAT_OES => {
                f16_to_f32(u16::from_le_bytes([src[2 * i], src[2 * i + 1]])) as f64
            }
            _ => 0.0,
        };
    }
    // Expand to RGBA by base format.
    match format {
        ALPHA => [0.0, 0.0, 0.0, v[0]],
        LUMINANCE => [v[0], v[0], v[0], 1.0],
        LUMINANCE_ALPHA => [v[0], v[0], v[0], v[1]],
        RED | RED_INTEGER | DEPTH_COMPONENT => [v[0], 0.0, 0.0, 1.0],
        RG | RG_INTEGER => [v[0], v[1], 0.0, 1.0],
        RGB | RGB_INTEGER | SRGB_EXT => [v[0], v[1], v[2], 1.0],
        _ => v,
    }
}

fn write_texel(out: &mut Vec<u8>, storage: TexFormat, v: [f64; 4]) {
    use TexFormat::*;
    let u8n = |x: f64| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let f = |out: &mut Vec<u8>, n: usize| {
        for x in &v[..n] {
            out.extend_from_slice(&(*x as f32).to_le_bytes());
        }
    };
    let h = |out: &mut Vec<u8>, n: usize| {
        for x in &v[..n] {
            out.extend_from_slice(&f32_to_f16(*x as f32).to_le_bytes());
        }
    };
    let ints = |out: &mut Vec<u8>, n: usize, bytes: usize| {
        for x in &v[..n] {
            let i = *x as i64;
            out.extend_from_slice(&i.to_le_bytes()[..bytes]);
        }
    };
    match storage {
        Rgba8 | Rgba8Srgb => out.extend_from_slice(&[u8n(v[0]), u8n(v[1]), u8n(v[2]), u8n(v[3])]),
        R8 => out.push(u8n(v[0])),
        Rg8 => out.extend_from_slice(&[u8n(v[0]), u8n(v[1])]),
        R16F => h(out, 1),
        Rg16F => h(out, 2),
        Rgba16F => h(out, 4),
        R32F => f(out, 1),
        Rg32F => f(out, 2),
        Rgba32F => f(out, 4),
        Rgb10a2 => {
            let c = |x: f64, m: f64| (x.clamp(0.0, 1.0) * m + 0.5) as u32;
            let p = c(v[0], 1023.0)
                | (c(v[1], 1023.0) << 10)
                | (c(v[2], 1023.0) << 20)
                | (c(v[3], 3.0) << 30);
            out.extend_from_slice(&p.to_le_bytes());
        }
        R8I | R8U => ints(out, 1, 1),
        Rg8I | Rg8U => ints(out, 2, 1),
        Rgba8I | Rgba8U => ints(out, 4, 1),
        R16I | R16U => ints(out, 1, 2),
        Rg16I | Rg16U => ints(out, 2, 2),
        Rgba16I | Rgba16U => ints(out, 4, 2),
        R32I | R32U => ints(out, 1, 4),
        Rg32I | Rg32U => ints(out, 2, 4),
        Rgba32I | Rgba32U => ints(out, 4, 4),
        Rg11b10F => h(out, 2),
        _ => out.extend(std::iter::repeat_n(0, storage.bytes_per_texel() as usize)),
    }
}

/// Pixel-store parameters for unpacking client data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unpack {
    pub alignment: u32,
    pub row_length: u32,
    pub skip_rows: u32,
    pub skip_pixels: u32,
    pub flip_y: bool,
    pub premultiply: bool,
}

impl Default for Unpack {
    fn default() -> Self {
        Unpack {
            alignment: 4,
            row_length: 0,
            skip_rows: 0,
            skip_pixels: 0,
            flip_y: false,
            premultiply: false,
        }
    }
}

/// Bytes a client image of `w`×`h`×`d` needs (the last row unpadded).
pub fn client_size(w: u32, h: u32, d: u32, format: u32, ty: u32, u: &Unpack) -> Option<u64> {
    if w == 0 || h == 0 || d == 0 {
        return Some(0);
    }
    let bpp = client_bpp(format, ty)? as u64;
    let rl = if u.row_length > 0 { u.row_length } else { w } as u64;
    let a = u.alignment.max(1) as u64;
    let row = (rl * bpp).div_ceil(a) * a;
    let rows = (u.skip_rows as u64 + h as u64) * d as u64;
    Some(row * (rows - 1) + (u.skip_pixels as u64 + w as u64) * bpp)
}

/// Converts client data to tightly packed texels of `storage`.
pub fn convert(
    src: &[u8],
    w: u32,
    h: u32,
    d: u32,
    format: u32,
    ty: u32,
    storage: TexFormat,
    u: &Unpack,
) -> Option<Vec<u8>> {
    let bpp = client_bpp(format, ty)? as usize;
    let rl = if u.row_length > 0 { u.row_length } else { w } as usize;
    let a = u.alignment.max(1) as usize;
    let row = (rl * bpp).div_ceil(a) * a;
    let need = client_size(w, h, d, format, ty, u)? as usize;
    if src.len() < need {
        return None;
    }
    let mut out = Vec::with_capacity(
        w as usize * h as usize * d as usize * storage.bytes_per_texel() as usize,
    );
    let direct = matches!(
        (storage, format, ty),
        (
            TexFormat::Rgba8 | TexFormat::Rgba8Srgb,
            RGBA | SRGB_ALPHA_EXT,
            UNSIGNED_BYTE
        )
    ) || matches!(
        (storage, format, ty),
        (TexFormat::Rgba32F, RGBA, FLOAT) | (TexFormat::Rgba16F, RGBA, HALF_FLOAT | HALF_FLOAT_OES)
    ) || matches!(
        (storage, format, ty),
        (TexFormat::R8, RED, UNSIGNED_BYTE)
            | (TexFormat::Rg8, RG, UNSIGNED_BYTE)
            | (TexFormat::R32F, RED, FLOAT)
            | (TexFormat::Rg32F, RG, FLOAT)
    ) || matches!(
        (storage, format),
        (
            TexFormat::R8U
                | TexFormat::R8I
                | TexFormat::Rg8U
                | TexFormat::Rg8I
                | TexFormat::Rgba8U
                | TexFormat::Rgba8I
                | TexFormat::R16U
                | TexFormat::R16I
                | TexFormat::Rg16U
                | TexFormat::Rg16I
                | TexFormat::Rgba16U
                | TexFormat::Rgba16I
                | TexFormat::R32U
                | TexFormat::R32I
                | TexFormat::Rg32U
                | TexFormat::Rg32I
                | TexFormat::Rgba32U
                | TexFormat::Rgba32I,
            _
        )
    );
    for z in 0..d as usize {
        for yy in 0..h as usize {
            let y = if u.flip_y { h as usize - 1 - yy } else { yy };
            let start = ((z * (u.skip_rows as usize + h as usize)) + u.skip_rows as usize + y)
                * row
                + u.skip_pixels as usize * bpp;
            let line = &src[start..start + w as usize * bpp];
            if direct && bpp == storage.bytes_per_texel() as usize && !u.premultiply {
                out.extend_from_slice(line);
                continue;
            }
            for x in 0..w as usize {
                let mut v = read_pixel(&line[x * bpp..], format, ty);
                if u.premultiply && format != RGBA_INTEGER {
                    v[0] *= v[3];
                    v[1] *= v[3];
                    v[2] *= v[3];
                }
                write_texel(&mut out, storage, v);
            }
        }
    }
    Some(out)
}

/// Converts RGBA8 pixels (straight alpha, top row first) of a DOM source
/// to the requested format/type and then storage, applying flip and
/// premultiplication.
pub fn convert_rgba8(
    rgba: &[u8],
    w: u32,
    h: u32,
    format: u32,
    ty: u32,
    storage: TexFormat,
    flip_y: bool,
    premultiply: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(w as usize * h as usize * storage.bytes_per_texel() as usize);
    let direct = matches!(storage, TexFormat::Rgba8 | TexFormat::Rgba8Srgb)
        && format == RGBA
        && ty == UNSIGNED_BYTE;
    for yy in 0..h as usize {
        let y = if flip_y { h as usize - 1 - yy } else { yy };
        let line = &rgba[y * w as usize * 4..(y + 1) * w as usize * 4];
        for px in line.as_chunks::<4>().0 {
            let mut p = [px[0], px[1], px[2], px[3]];
            if premultiply {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * px[3] as u32 + 127) / 255) as u8;
                }
            }
            if direct {
                out.extend_from_slice(&p);
                continue;
            }
            let f = |c: u8| c as f64 / 255.0;
            let v = match format {
                ALPHA => [0.0, 0.0, 0.0, f(p[3])],
                LUMINANCE => [f(p[0]), f(p[0]), f(p[0]), 1.0],
                LUMINANCE_ALPHA => [f(p[0]), f(p[0]), f(p[0]), f(p[3])],
                RED => [f(p[0]), 0.0, 0.0, 1.0],
                RG => [f(p[0]), f(p[1]), 0.0, 1.0],
                RGB | SRGB_EXT => [f(p[0]), f(p[1]), f(p[2]), 1.0],
                _ => [f(p[0]), f(p[1]), f(p[2]), f(p[3])],
            };
            // 16-bit packed types quantize (RGBA4 etc.): stored as RGBA8.
            write_texel(&mut out, storage, v);
        }
    }
    out
}

/// Packs readback texels (`src`, GL row order, `storage` layout) into
/// client `format`/`ty` with `PACK_ALIGNMENT`.
pub fn pack(
    src: &[u8],
    w: u32,
    h: u32,
    storage: TexFormat,
    format: u32,
    ty: u32,
    alignment: u32,
) -> Option<Vec<u8>> {
    let bpp = client_bpp(format, ty)? as usize;
    let a = alignment.max(1) as usize;
    let row = (w as usize * bpp).div_ceil(a) * a;
    let sb = storage.bytes_per_texel() as usize;
    let mut out = vec![0u8; row * h as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let t = &src[(y * w as usize + x) * sb..];
            let v: [f64; 4] = match storage {
                TexFormat::Rgba8 | TexFormat::Rgba8Srgb => [
                    t[0] as f64 / 255.0,
                    t[1] as f64 / 255.0,
                    t[2] as f64 / 255.0,
                    t[3] as f64 / 255.0,
                ],
                TexFormat::Rgba32F => {
                    let g = |i: usize| {
                        f32::from_le_bytes([t[4 * i], t[4 * i + 1], t[4 * i + 2], t[4 * i + 3]])
                            as f64
                    };
                    [g(0), g(1), g(2), g(3)]
                }
                TexFormat::Rgba16F => {
                    let g =
                        |i: usize| f16_to_f32(u16::from_le_bytes([t[2 * i], t[2 * i + 1]])) as f64;
                    [g(0), g(1), g(2), g(3)]
                }
                TexFormat::R8 => [t[0] as f64 / 255.0, 0.0, 0.0, 1.0],
                TexFormat::Rg8 => [t[0] as f64 / 255.0, t[1] as f64 / 255.0, 0.0, 1.0],
                TexFormat::Rgba8U => [t[0] as f64, t[1] as f64, t[2] as f64, t[3] as f64],
                TexFormat::Rgba32U | TexFormat::Rgba32I => {
                    let g = |i: usize| {
                        let b = [t[4 * i], t[4 * i + 1], t[4 * i + 2], t[4 * i + 3]];
                        if storage == TexFormat::Rgba32I {
                            i32::from_le_bytes(b) as f64
                        } else {
                            u32::from_le_bytes(b) as f64
                        }
                    };
                    [g(0), g(1), g(2), g(3)]
                }
                _ => [0.0; 4],
            };
            let o = &mut out[y * row + x * bpp..y * row + (x + 1) * bpp];
            let comps = match format {
                ALPHA | RED | RED_INTEGER => 1,
                RG | RG_INTEGER => 2,
                RGB | RGB_INTEGER => 3,
                _ => 4,
            };
            let sel = |i: usize| if format == ALPHA { v[3] } else { v[i] };
            match ty {
                UNSIGNED_BYTE => {
                    for i in 0..comps {
                        o[i] = if format == RGBA_INTEGER {
                            sel(i) as u8
                        } else {
                            (sel(i).clamp(0.0, 1.0) * 255.0 + 0.5) as u8
                        };
                    }
                }
                FLOAT => {
                    for i in 0..comps {
                        o[4 * i..4 * i + 4].copy_from_slice(&(sel(i) as f32).to_le_bytes());
                    }
                }
                HALF_FLOAT | HALF_FLOAT_OES => {
                    for i in 0..comps {
                        o[2 * i..2 * i + 2]
                            .copy_from_slice(&f32_to_f16(sel(i) as f32).to_le_bytes());
                    }
                }
                UNSIGNED_INT => {
                    for i in 0..comps {
                        o[4 * i..4 * i + 4].copy_from_slice(&(sel(i) as u32).to_le_bytes());
                    }
                }
                INT => {
                    for i in 0..comps {
                        o[4 * i..4 * i + 4].copy_from_slice(&(sel(i) as i32).to_le_bytes());
                    }
                }
                UNSIGNED_SHORT_5_6_5 => {
                    let c = |x: f64, m: f64| (x.clamp(0.0, 1.0) * m + 0.5) as u16;
                    let p = (c(v[0], 31.0) << 11) | (c(v[1], 63.0) << 5) | c(v[2], 31.0);
                    o.copy_from_slice(&p.to_le_bytes());
                }
                UNSIGNED_SHORT_4_4_4_4 => {
                    let c = |x: f64| (x.clamp(0.0, 1.0) * 15.0 + 0.5) as u16;
                    let p = (c(v[0]) << 12) | (c(v[1]) << 8) | (c(v[2]) << 4) | c(v[3]);
                    o.copy_from_slice(&p.to_le_bytes());
                }
                UNSIGNED_SHORT_5_5_5_1 => {
                    let c = |x: f64, m: f64| (x.clamp(0.0, 1.0) * m + 0.5) as u16;
                    let p = (c(v[0], 31.0) << 11)
                        | (c(v[1], 31.0) << 6)
                        | (c(v[2], 31.0) << 1)
                        | c(v[3], 1.0);
                    o.copy_from_slice(&p.to_le_bytes());
                }
                _ => return None,
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_round_trip() {
        for f in [0.0f32, 1.0, -2.5, 0.000061035156, 65504.0, 0.33325195] {
            assert_eq!(f16_to_f32(f32_to_f16(f)), f, "{f}");
        }
        assert!(f16_to_f32(f32_to_f16(1e6)).is_infinite());
    }

    #[test]
    fn unpack_alignment_flip_and_formats() {
        // 1x2 RGB with alignment 4: rows padded to 4 bytes.
        let src = [10, 20, 30, 0, 40, 50, 60];
        let u = Unpack {
            flip_y: true,
            ..Default::default()
        };
        let out = convert(&src, 1, 2, 1, RGB, UNSIGNED_BYTE, TexFormat::Rgba8, &u).unwrap();
        assert_eq!(out, vec![40, 50, 60, 255, 10, 20, 30, 255]);
        let lum = convert(
            &[128],
            1,
            1,
            1,
            LUMINANCE,
            UNSIGNED_BYTE,
            TexFormat::Rgba8,
            &Unpack::default(),
        )
        .unwrap();
        assert_eq!(lum, vec![128, 128, 128, 255]);
        let a = convert(
            &[7],
            1,
            1,
            1,
            ALPHA,
            UNSIGNED_BYTE,
            TexFormat::Rgba8,
            &Unpack::default(),
        )
        .unwrap();
        assert_eq!(a, vec![0, 0, 0, 7]);
        assert!(
            convert(
                &[1, 2],
                1,
                1,
                1,
                RGB,
                UNSIGNED_BYTE,
                TexFormat::Rgba8,
                &Unpack::default()
            )
            .is_none()
        );
    }

    #[test]
    fn pack_with_alignment() {
        let px = [255, 0, 0, 255, 0, 255, 0, 255];
        let out = pack(&px, 1, 2, TexFormat::Rgba8, RGB, UNSIGNED_BYTE, 4).unwrap();
        assert_eq!(out, vec![255, 0, 0, 0, 0, 255, 0, 0]);
    }
}
