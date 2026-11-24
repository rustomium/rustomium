//! The bundled libvpx VP8 and VP9 decoders (docs/design-media.md §3.2)
//! behind a safe API: [`VpxDecoder`] decodes one frame's data at a time
//! (one WebM/IVF frame; VP9 superframes and hidden frames are handled
//! inside libvpx) into [`Picture`]s.
//!
//! libvpx 1.17.0 is built from vendored sources by `build.rs`: on x86_64
//! with SIMD and nasm assembly picked at run time, elsewhere (or without
//! nasm, or with the `no-asm` feature) as portable C; [`build_config`]
//! says which. VP9 profiles 0-3 are supported, including 10- and 12-bit
//! (`CONFIG_VP9_HIGHBITDEPTH`); frames larger than 8192x8192 are refused.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
use std::fmt;

use crate::video::{
    Chroma, Cicp, Picture, RawPicture, RawPlane, VideoError, c_message, copy_picture,
};

/// libvpx's codec interface (opaque).
#[repr(C)]
struct VpxCodecIface {
    _private: [u8; 0],
}

/// `vpx_codec_ctx_t` (vpx/vpx_codec.h).
#[repr(C)]
struct VpxCodecCtx {
    name: *const c_char,
    iface: *const VpxCodecIface,
    err: c_int,
    err_detail: *const c_char,
    init_flags: c_long,
    config: *const c_void,
    priv_: *mut c_void,
}

/// `vpx_codec_dec_cfg_t` (vpx/vpx_decoder.h).
#[repr(C)]
struct VpxCodecDecCfg {
    threads: c_uint,
    w: c_uint,
    h: c_uint,
}

/// `vpx_image_t` (vpx/vpx_image.h).
#[repr(C)]
struct VpxImage {
    fmt: c_int,
    cs: c_int,
    range: c_int,
    w: c_uint,
    h: c_uint,
    bit_depth: c_uint,
    d_w: c_uint,
    d_h: c_uint,
    r_w: c_uint,
    r_h: c_uint,
    x_chroma_shift: c_uint,
    y_chroma_shift: c_uint,
    planes: [*mut u8; 4],
    stride: [c_int; 4],
    bps: c_int,
    user_priv: *mut c_void,
    img_data: *mut u8,
    img_data_owner: c_int,
    self_allocd: c_int,
    fb_priv: *mut c_void,
}

// vpx/vpx_image.h, vpx/vpx_decoder.h, vpx/vp8dx.h.
const VPX_IMAGE_ABI_VERSION: c_int = 5;
const VPX_CODEC_ABI_VERSION: c_int = 4 + VPX_IMAGE_ABI_VERSION;
const VPX_DECODER_ABI_VERSION: c_int = 3 + VPX_CODEC_ABI_VERSION;
const VPX_IMG_FMT_PLANAR: c_int = 0x100;
const VPX_IMG_FMT_HIGHBITDEPTH: c_int = 0x800;
const VPX_IMG_FMT_I420: c_int = VPX_IMG_FMT_PLANAR | 2;
const VPX_IMG_FMT_I422: c_int = VPX_IMG_FMT_PLANAR | 5;
const VPX_IMG_FMT_I444: c_int = VPX_IMG_FMT_PLANAR | 6;
const VPX_CR_FULL_RANGE: c_int = 1;
/// `VP8_DECODER_CTRL_ID_START` (256) + 12 in `enum vp8_dec_control_id`.
const VP9D_SET_ROW_MT: c_int = 268;

// SAFETY: these are the documented libvpx 1.17 entry points
// (vpx/vpx_decoder.h, vpx/vpx_codec.h, vpx/vp8dx.h), compiled into this
// crate by build.rs, declared with matching C signatures and struct layouts
// (above).
unsafe extern "C" {
    fn vpx_codec_vp8_dx() -> *const VpxCodecIface;
    fn vpx_codec_vp9_dx() -> *const VpxCodecIface;
    fn vpx_codec_dec_init_ver(
        ctx: *mut VpxCodecCtx,
        iface: *const VpxCodecIface,
        cfg: *const VpxCodecDecCfg,
        flags: c_long,
        ver: c_int,
    ) -> c_int;
    fn vpx_codec_decode(
        ctx: *mut VpxCodecCtx,
        data: *const u8,
        data_sz: c_uint,
        user_priv: *mut c_void,
        deadline: c_long,
    ) -> c_int;
    fn vpx_codec_get_frame(ctx: *mut VpxCodecCtx, iter: *mut *const c_void) -> *mut VpxImage;
    fn vpx_codec_control_(ctx: *mut VpxCodecCtx, ctrl_id: c_int, ...) -> c_int;
    fn vpx_codec_destroy(ctx: *mut VpxCodecCtx) -> c_int;
    fn vpx_codec_err_to_string(err: c_int) -> *const c_char;
    fn vpx_codec_error_detail(ctx: *const VpxCodecCtx) -> *const c_char;
}

/// Which libvpx configuration this crate was built with: `"x86_64"` (SIMD
/// and assembly, chosen at run time) or `"generic"` (portable C).
pub fn build_config() -> &'static str {
    env!("RUSTOMIUM_VPX_CONFIG")
}

/// Most threads a decoder is given.
pub const MAX_THREADS: u32 = 16;

/// Longest frame accepted (a 4K VP9 key frame is well under 2 MB).
pub const MAX_FRAME_BYTES: usize = 64 << 20;

/// The codec of a [`VpxDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VpxCodec {
    /// VP8.
    Vp8,
    /// VP9 (profiles 0-3, 8/10/12-bit).
    Vp9,
}

/// A VP8 or VP9 decoder.
pub struct VpxDecoder {
    /// Boxed: libvpx's state is reached through this struct, so it must not
    /// move after `vpx_codec_dec_init_ver`.
    ctx: Box<VpxCodecCtx>,
    codec: VpxCodec,
}

// SAFETY: the decoder state is owned by this value and used only through
// `&mut self` (or in `drop`); libvpx's worker threads are private to it and
// joined by `vpx_codec_destroy`. libvpx has no thread-affine state.
unsafe impl Send for VpxDecoder {}

impl fmt::Debug for VpxDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VpxDecoder")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

fn err_string(code: c_int) -> String {
    // SAFETY: vpx_codec_err_to_string returns a static string for any code.
    let s = unsafe { c_message(vpx_codec_err_to_string(code)) };
    s.unwrap_or_else(|| format!("error {code}"))
}

impl VpxDecoder {
    /// A decoder for `codec` using up to `threads` threads (clamped to
    /// 1..=[`MAX_THREADS`]); VP9 also decodes rows in parallel (row-MT).
    pub fn new(codec: VpxCodec, threads: u32) -> Result<Self, VideoError> {
        let threads = threads.clamp(1, MAX_THREADS);
        let mut ctx = Box::new(VpxCodecCtx {
            name: std::ptr::null(),
            iface: std::ptr::null(),
            err: 0,
            err_detail: std::ptr::null(),
            init_flags: 0,
            config: std::ptr::null(),
            priv_: std::ptr::null_mut(),
        });
        let cfg = VpxCodecDecCfg {
            threads,
            w: 0,
            h: 0,
        };
        // SAFETY: the interface getters return pointers to static interface
        // descriptions; `ctx` and `cfg` are valid for the call (libvpx copies
        // `cfg`) and `ctx` stays at the same address (boxed) until
        // `vpx_codec_destroy` in `drop`.
        let res = unsafe {
            let iface = match codec {
                VpxCodec::Vp8 => vpx_codec_vp8_dx(),
                VpxCodec::Vp9 => vpx_codec_vp9_dx(),
            };
            vpx_codec_dec_init_ver(&mut *ctx, iface, &cfg, 0, VPX_DECODER_ABI_VERSION)
        };
        if res != 0 {
            // A failed init leaves nothing to destroy (vpx_decoder.h).
            return Err(VideoError::Init(err_string(res)));
        }
        let mut decoder = VpxDecoder { ctx, codec };
        if codec == VpxCodec::Vp9 && threads > 1 {
            // SAFETY: `ctx` is an initialized decoder; VP9D_SET_ROW_MT takes
            // an `int` (vp8dx.h, VPX_CTRL_USE_TYPE(VP9D_SET_ROW_MT, int)).
            let res = unsafe { vpx_codec_control_(&mut *decoder.ctx, VP9D_SET_ROW_MT, 1 as c_int) };
            if res != 0 {
                return Err(VideoError::Init(format!(
                    "cannot enable VP9 row multithreading: {}",
                    err_string(res)
                )));
            }
        }
        Ok(decoder)
    }

    /// The codec.
    pub fn codec(&self) -> VpxCodec {
        self.codec
    }

    /// Decodes one frame's data (`pts` is passed through to the pictures);
    /// returns the pictures it produced: normally 0 (a frame that is not
    /// shown, such as a VP9 alt-ref) or 1. Empty data produces nothing.
    /// After an error the decoder can go on with the next key frame.
    pub fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<Picture>, VideoError> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data.len() > MAX_FRAME_BYTES {
            return Err(VideoError::Decode("frame too large".into()));
        }
        let ctx: *mut VpxCodecCtx = &mut *self.ctx;
        // SAFETY: `ctx` is an initialized decoder used only through `&mut
        // self`; `data` is valid for `data.len()` bytes (which fits a
        // `c_uint`, checked above) during the call and libvpx does not keep
        // it afterwards (no input fragments mode).
        let res = unsafe {
            vpx_codec_decode(
                ctx,
                data.as_ptr(),
                data.len() as c_uint,
                std::ptr::null_mut(),
                0,
            )
        };
        if res != 0 {
            // SAFETY: `ctx` is initialized; the detail string (if any) lives
            // in the context until the next call, and is copied here.
            let detail = unsafe { c_message(vpx_codec_error_detail(ctx)) };
            let mut msg = err_string(res);
            if let Some(d) = detail {
                msg = format!("{msg}: {d}");
            }
            return Err(VideoError::Decode(msg));
        }
        let mut out = Vec::new();
        let mut iter: *const c_void = std::ptr::null();
        loop {
            // SAFETY: `ctx` is initialized; `iter` is the iterator state
            // libvpx expects (null at first).
            let img = unsafe { vpx_codec_get_frame(ctx, &mut iter) };
            if img.is_null() {
                break;
            }
            // SAFETY: a non-null image from vpx_codec_get_frame is valid
            // until the next decode call on this decoder.
            let img = unsafe { &*img };
            // SAFETY: libvpx's image planes hold `h` rows of `stride` bytes
            // for the format's plane sizes (`d_w`/`d_h` are at most the
            // allocated `w`/`h`, which `image()` checks); the image stays
            // valid during the copy.
            out.push(unsafe { copy_picture(&image(img, self.codec, pts)?) }?);
        }
        Ok(out)
    }
}

/// Describes a libvpx image for [`copy_picture`], refusing formats we do not
/// support.
fn image(img: &VpxImage, codec: VpxCodec, pts: i64) -> Result<RawPicture, VideoError> {
    let high = img.fmt & VPX_IMG_FMT_HIGHBITDEPTH != 0;
    let chroma = match img.fmt & !VPX_IMG_FMT_HIGHBITDEPTH {
        VPX_IMG_FMT_I420 => Chroma::Cs420,
        VPX_IMG_FMT_I422 => Chroma::Cs422,
        VPX_IMG_FMT_I444 => Chroma::Cs444,
        other => {
            return Err(VideoError::Decode(format!(
                "unsupported picture format {other:#x} (4:4:0?)"
            )));
        }
    };
    if (img.x_chroma_shift, img.y_chroma_shift) != chroma.shifts() {
        return Err(VideoError::Decode("inconsistent chroma subsampling".into()));
    }
    if img.d_w > img.w || img.d_h > img.h {
        return Err(VideoError::Decode(
            "display size larger than the picture".into(),
        ));
    }
    let matrix = match (codec, img.cs) {
        (VpxCodec::Vp8, _) => 6,
        (_, 1) | (_, 3) => 6, // BT.601, SMPTE 170M
        (_, 2) => 1,          // BT.709
        (_, 4) => 7,          // SMPTE 240M
        (_, 5) => 9,          // BT.2020 non-constant luminance
        (_, 7) => 0,          // sRGB: GBR planes
        _ => 2,
    };
    let cicp = Cicp {
        // sRGB in VP9 means BT.709 primaries with the sRGB transfer.
        primaries: if matrix == 0 { 1 } else { 2 },
        transfer: if matrix == 0 { 13 } else { 2 },
        matrix,
        full_range: img.range == VPX_CR_FULL_RANGE,
    };
    let plane = |i: usize| RawPlane {
        ptr: img.planes[i],
        stride: img.stride[i] as isize,
    };
    Ok(RawPicture {
        width: img.d_w,
        height: img.d_h,
        bit_depth: img.bit_depth,
        high,
        chroma,
        planes: [plane(0), plane(1), plane(2)],
        pts,
        cicp,
    })
}

impl Drop for VpxDecoder {
    fn drop(&mut self) {
        // SAFETY: `ctx` was initialized by vpx_codec_dec_init_ver in `new`
        // and is destroyed exactly once, here.
        unsafe {
            vpx_codec_destroy(&mut *self.ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoders_open_and_close() {
        for codec in [VpxCodec::Vp8, VpxCodec::Vp9] {
            for threads in [0, 1, 4, 1000] {
                let d = VpxDecoder::new(codec, threads).unwrap();
                assert_eq!(d.codec(), codec);
            }
        }
        assert!(matches!(build_config(), "x86_64" | "generic"));
    }

    #[test]
    fn empty_data_produces_nothing() {
        let mut d = VpxDecoder::new(VpxCodec::Vp9, 1).unwrap();
        assert!(d.decode(&[], 0).unwrap().is_empty());
    }
}
