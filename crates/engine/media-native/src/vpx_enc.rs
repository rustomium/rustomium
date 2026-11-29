//! The bundled libvpx VP8 and VP9 real-time encoders (WebRTC v3,
//! docs/design-webrtc.md §13.5) behind a safe API: [`VpxEncoder`] encodes
//! I420 pictures ([`I420`]) into VP8 or VP9 frames for RTP.
//!
//! The encoder's configuration is filled by a small C shim with libvpx's
//! own headers (`src/vpx_enc_shim.c`): `vpx_codec_enc_cfg_t` is large and
//! changes between libvpx versions, so its layout stays on the C side.

use std::ffi::{c_int, c_uchar, c_uint, c_ulong};
use std::fmt;

use crate::video::VideoError;
use crate::vpx::VpxCodec;

#[repr(C)]
struct RvpxEnc {
    _private: [u8; 0],
}

// SAFETY: the shim's functions (src/vpx_enc_shim.c), compiled into this
// crate by build.rs, declared with their C signatures (`size_t` is
// `usize`, `long long` is `i64`, `unsigned long` is `c_ulong`).
unsafe extern "C" {
    fn rustomium_vpx_enc_new(
        vp9: c_int,
        w: c_uint,
        h: c_uint,
        kbps: c_uint,
        threads: c_uint,
        err: *mut c_int,
    ) -> *mut RvpxEnc;
    fn rustomium_vpx_enc_set_rate(e: *mut RvpxEnc, kbps: c_uint) -> c_int;
    #[allow(clippy::too_many_arguments)]
    fn rustomium_vpx_enc_encode(
        e: *mut RvpxEnc,
        y: *const c_uchar,
        ys: c_int,
        u: *const c_uchar,
        us: c_int,
        v: *const c_uchar,
        vs: c_int,
        pts: i64,
        duration: c_ulong,
        force_key: c_int,
    ) -> c_int;
    fn rustomium_vpx_enc_next(
        e: *mut RvpxEnc,
        data: *mut *const c_uchar,
        len: *mut usize,
        key: *mut c_int,
    ) -> c_int;
    fn rustomium_vpx_enc_free(e: *mut RvpxEnc);
}

/// An I420 picture to encode (8-bit, 4:2:0, borrowed planes).
#[derive(Debug, Clone, Copy)]
pub struct I420<'a> {
    /// Luma width.
    pub width: u32,
    /// Luma height.
    pub height: u32,
    /// The Y plane and its stride.
    pub y: (&'a [u8], usize),
    /// The U plane and its stride.
    pub u: (&'a [u8], usize),
    /// The V plane and its stride.
    pub v: (&'a [u8], usize),
}

impl I420<'_> {
    /// Checks that the planes hold the picture (so no FFI call reads out of
    /// bounds).
    pub fn check(&self) -> Result<(), VideoError> {
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return Err(VideoError::new(format!("bad picture size {w}x{h}")));
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let fits = |(p, s): (&[u8], usize), pw: usize, ph: usize| {
            s >= pw && s <= i32::MAX as usize && p.len() >= s * (ph - 1) + pw
        };
        if fits(self.y, w, h) && fits(self.u, cw, ch) && fits(self.v, cw, ch) {
            Ok(())
        } else {
            Err(VideoError::new("picture planes too small"))
        }
    }
}

/// An encoded video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideo {
    /// The frame (VP8/VP9 bitstream, or H.264 Annex B).
    pub data: Vec<u8>,
    /// A key frame.
    pub keyframe: bool,
}

/// A VP8 or VP9 encoder for one picture size.
pub struct VpxEncoder {
    raw: *mut RvpxEnc,
    codec: VpxCodec,
    width: u32,
    height: u32,
    kbps: u32,
}

// SAFETY: the encoder state is owned by this value and used only through
// `&mut self`; libvpx keeps no thread-local state for it.
unsafe impl Send for VpxEncoder {}

impl fmt::Debug for VpxEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VpxEncoder")
            .field("codec", &self.codec)
            .field("size", &(self.width, self.height))
            .field("kbps", &self.kbps)
            .finish_non_exhaustive()
    }
}

impl VpxEncoder {
    /// A real-time encoder for `width`×`height` pictures at `bitrate`
    /// bit/s, with up to `threads` threads.
    pub fn new(
        codec: VpxCodec,
        width: u32,
        height: u32,
        bitrate: u32,
        threads: u32,
    ) -> Result<VpxEncoder, VideoError> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(VideoError::new(format!(
                "bad picture size {width}x{height}"
            )));
        }
        let kbps = (bitrate / 1000).max(10);
        let mut err: c_int = 0;
        // SAFETY: plain arguments and a valid out pointer.
        let raw = unsafe {
            rustomium_vpx_enc_new(
                c_int::from(codec == VpxCodec::Vp9),
                width,
                height,
                kbps,
                threads.clamp(1, 8),
                &mut err,
            )
        };
        if raw.is_null() {
            return Err(VideoError::new(format!(
                "cannot create the {codec:?} encoder (libvpx error {err})"
            )));
        }
        Ok(VpxEncoder {
            raw,
            codec,
            width,
            height,
            kbps,
        })
    }

    /// The codec.
    pub fn codec(&self) -> VpxCodec {
        self.codec
    }

    /// The picture size it encodes.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Changes the target bitrate (bit/s).
    pub fn set_bitrate(&mut self, bitrate: u32) {
        let kbps = (bitrate / 1000).max(10);
        if kbps != self.kbps {
            self.kbps = kbps;
            // SAFETY: `self.raw` is a live encoder.
            unsafe { rustomium_vpx_enc_set_rate(self.raw, kbps) };
        }
    }

    /// Encodes `picture` (its size must be the encoder's) at `pts_90k`
    /// (90 kHz units) lasting `duration_90k`; `keyframe` forces a key
    /// frame. Returns the frames produced (none when the rate control
    /// dropped the picture).
    pub fn encode(
        &mut self,
        picture: &I420<'_>,
        pts_90k: i64,
        duration_90k: u32,
        keyframe: bool,
    ) -> Result<Vec<EncodedVideo>, VideoError> {
        picture.check()?;
        if (picture.width, picture.height) != (self.width, self.height) {
            return Err(VideoError::new("picture size differs from the encoder's"));
        }
        // SAFETY: `self.raw` is live; the planes were checked to hold a
        // picture of the encoder's size with the given strides (libvpx
        // only reads them, during this call).
        let r = unsafe {
            rustomium_vpx_enc_encode(
                self.raw,
                picture.y.0.as_ptr(),
                picture.y.1 as c_int,
                picture.u.0.as_ptr(),
                picture.u.1 as c_int,
                picture.v.0.as_ptr(),
                picture.v.1 as c_int,
                pts_90k,
                c_ulong::from(duration_90k.max(1)),
                c_int::from(keyframe),
            )
        };
        if r != 0 {
            return Err(VideoError::new(format!("libvpx encode error {r}")));
        }
        let mut out = Vec::new();
        loop {
            let mut data: *const c_uchar = std::ptr::null();
            let mut len = 0usize;
            let mut key: c_int = 0;
            // SAFETY: valid out pointers; the packet's buffer stays valid
            // until the next encode call, and is copied at once.
            let got = unsafe { rustomium_vpx_enc_next(self.raw, &mut data, &mut len, &mut key) };
            if got == 0 {
                break;
            }
            if data.is_null() || len == 0 {
                continue;
            }
            // SAFETY: libvpx's packet: `len` readable bytes at `data`.
            let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
            out.push(EncodedVideo {
                data: bytes,
                keyframe: key != 0,
            });
        }
        Ok(out)
    }
}

impl Drop for VpxEncoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `rustomium_vpx_enc_new` and is freed once.
        unsafe { rustomium_vpx_enc_free(self.raw) };
    }
}

/// Test helpers shared by the encoder tests: a synthetic picture and PSNR.
#[cfg(test)]
pub(crate) mod testpic {
    /// A moving gradient with a square (I420, tightly packed).
    pub(crate) fn picture(w: u32, h: u32, t: u32) -> Vec<u8> {
        let (w, h) = (w as usize, h as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut out = vec![0u8; w * h + 2 * cw * ch];
        for y in 0..h {
            for x in 0..w {
                let sq = (x + t as usize * 2) % w < w / 4 && y > h / 4 && y < h / 2;
                out[y * w + x] = if sq { 235 } else { ((x * 200 / w) + 16) as u8 };
            }
        }
        for y in 0..ch {
            for x in 0..cw {
                out[w * h + y * cw + x] = (64 + x * 128 / cw) as u8;
                out[w * h + cw * ch + y * cw + x] = (64 + y * 128 / ch) as u8;
            }
        }
        out
    }

    /// Luma PSNR of `a` (tightly packed) against plane 0 of `p`.
    pub(crate) fn psnr(a: &[u8], p: &crate::video::Picture) -> f64 {
        let (w, h) = (p.width as usize, p.height as usize);
        let (off, stride) = p.planes[0];
        let mut se = 0f64;
        for y in 0..h {
            for x in 0..w {
                let d = f64::from(a[y * w + x]) - f64::from(p.data[off + y * stride + x]);
                se += d * d;
            }
        }
        let mse = se / (w * h) as f64;
        if mse == 0.0 {
            99.0
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testpic::{picture, psnr};
    use super::*;
    use crate::vpx::VpxDecoder;

    fn planes(buf: &[u8], w: u32, h: u32) -> I420<'_> {
        let (wu, hu) = (w as usize, h as usize);
        let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
        I420 {
            width: w,
            height: h,
            y: (&buf[..wu * hu], wu),
            u: (&buf[wu * hu..wu * hu + cw * ch], cw),
            v: (&buf[wu * hu + cw * ch..], cw),
        }
    }

    fn round_trip(codec: VpxCodec) {
        let (w, h) = (320, 240);
        let mut enc = VpxEncoder::new(codec, w, h, 800_000, 2).unwrap();
        let mut dec = VpxDecoder::new(codec, 1).unwrap();
        let mut frames = 0;
        let mut keys = 0;
        let mut worst = f64::MAX;
        for t in 0..30u32 {
            let pic = picture(w, h, t);
            let force = t == 20;
            let out = enc
                .encode(&planes(&pic, w, h), i64::from(t) * 3000, 3000, force)
                .unwrap();
            for f in out {
                frames += 1;
                if f.keyframe {
                    keys += 1;
                }
                if t == 0 || force {
                    assert!(f.keyframe, "frame {t} is a key frame");
                }
                let pics = dec.decode(&f.data, i64::from(t)).unwrap();
                for p in pics {
                    assert_eq!((p.width, p.height), (w, h));
                    if t >= 5 {
                        worst = worst.min(psnr(&pic, &p));
                    }
                }
            }
        }
        assert!(frames >= 25, "{frames} frames");
        assert_eq!(keys, 2, "the first and the forced key frame");
        assert!(worst > 30.0, "{codec:?}: worst PSNR {worst:.1} dB");
        enc.set_bitrate(200_000);
        let pic = picture(w, h, 40);
        assert!(
            enc.encode(&planes(&pic, w, h), 40 * 3000, 3000, false)
                .is_ok()
        );
        let small = picture(160, 120, 0);
        assert!(
            enc.encode(&planes(&small, 160, 120), 0, 3000, false)
                .is_err()
        );
    }

    #[test]
    fn vp8_round_trip() {
        round_trip(VpxCodec::Vp8);
    }

    #[test]
    fn vp9_round_trip() {
        round_trip(VpxCodec::Vp9);
    }

    #[test]
    fn planes_are_checked() {
        let buf = vec![0u8; 100];
        let p = I420 {
            width: 64,
            height: 64,
            y: (&buf, 64),
            u: (&buf, 32),
            v: (&buf, 32),
        };
        assert!(p.check().is_err());
        assert!(VpxEncoder::new(VpxCodec::Vp8, 0, 10, 100_000, 1).is_err());
    }
}
