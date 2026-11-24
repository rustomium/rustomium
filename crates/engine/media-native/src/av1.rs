//! The bundled AV1 decoder (docs/design-media.md §3.2): rav1d, the Rust
//! port of dav1d, called through its dav1d-compatible C API (its Rust API
//! is not public yet), behind a safe API: [`Av1Decoder`].
//!
//! rav1d decodes on its own worker threads. With frame threading (more
//! than one frame in flight) a picture comes out up to
//! [`Av1Decoder::frame_delay`] frames after its data went in; call
//! [`Av1Decoder::drain`] at the end of the stream for the rest.
//!
//! Without the crate's `asm` feature rav1d runs its Rust fallbacks only
//! (3-5x slower than with its assembly).

use std::fmt;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dLogger, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_flush,
    dav1d_get_frame_delay, dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::video::{
    Chroma, Cicp, MAX_DIMENSION, Picture, RawPicture, RawPlane, VideoError, copy_picture,
};

/// `DAV1D_ERR(EAGAIN)`.
const EAGAIN: i32 = -libc::EAGAIN;

/// Fewest threads (and frames in flight) a decoder is given; see
/// [`Av1Decoder::new`].
pub const MIN_THREADS: u32 = 2;
/// Most threads a decoder is given.
pub const MAX_THREADS: u32 = 64;
/// Most frames in flight with frame threading (bounds the output delay).
pub const MAX_FRAME_DELAY: u32 = 4;
/// Longest temporal unit accepted.
pub const MAX_FRAME_BYTES: usize = 64 << 20;

/// Upper bound of send/receive rounds for one call: rav1d makes progress
/// on every round, so hitting it means a bug, reported as an error rather
/// than a hang.
const MAX_ROUNDS: usize = 100_000;

/// An AV1 decoder.
pub struct Av1Decoder {
    ctx: Dav1dContext,
    frame_delay: u32,
}

// SAFETY: a dav1d context may be used from any thread, one call at a time
// (dav1d.h); this value is only used through `&mut self` (and `drop`), and
// rav1d's context is reference counted and internally synchronized.
unsafe impl Send for Av1Decoder {}

impl fmt::Debug for Av1Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av1Decoder")
            .field("frame_delay", &self.frame_delay)
            .finish_non_exhaustive()
    }
}

fn decode_err(what: &str, code: i32) -> VideoError {
    VideoError::Decode(format!("{what} failed (error {code})"))
}

/// The data of one call, owned by rav1d until consumed or unreferenced.
struct Data(Dav1dData);

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid (possibly empty) Dav1dData; unref on
        // an empty one does nothing.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut self.0))) };
    }
}

impl Av1Decoder {
    /// A decoder using `threads` worker threads (clamped to
    /// 2..=[`MAX_THREADS`]) with `min(ceil(sqrt(threads)), MAX_FRAME_DELAY)`
    /// (at least 2) frames in flight, which keeps the output delay small
    /// for playback.
    ///
    /// At least two threads and two frames in flight: rav1d 1.1.0 panics
    /// (and, inside its C API, aborts the process) when a frame fails to
    /// decode with a single frame context (`src/decode.rs`,
    /// `rav1d_submit_frame` calls `on_error` after
    /// `rav1d_decode_frame_exit` cleared the frame header it unwraps), so a
    /// corrupt AV1 frame would kill the media process. The frame-threaded
    /// path handles the same errors.
    pub fn new(threads: u32) -> Result<Self, VideoError> {
        let threads = threads.clamp(MIN_THREADS, MAX_THREADS);
        let delay = (threads as f64).sqrt().ceil() as u32;
        let delay = delay.clamp(MIN_THREADS, MAX_FRAME_DELAY);
        let mut s = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: dav1d_default_settings writes a complete Dav1dSettings to
        // the (uninitialized) memory it is given.
        let mut s = unsafe {
            dav1d_default_settings(NonNull::new_unchecked(s.as_mut_ptr()));
            s.assume_init()
        };
        s.n_threads = threads as i32;
        s.max_frame_delay = delay as i32;
        // Refuse frames larger than we accept anyway (bounds allocations).
        s.frame_size_limit = MAX_DIMENSION * MAX_DIMENSION;
        // No logging to stderr from the media process.
        // SAFETY: a logger without a callback never calls anything.
        s.logger = unsafe { Dav1dLogger::new(None, None) };
        // SAFETY: `s` is valid settings, read during the call.
        let delay = unsafe { dav1d_get_frame_delay(Some(NonNull::from(&mut s))) };
        if delay.0 < 0 {
            return Err(VideoError::Init(format!(
                "invalid settings (error {})",
                delay.0
            )));
        }
        let mut ctx: Option<Dav1dContext> = None;
        // SAFETY: `ctx` is writable and `s` readable for the call; on
        // success `ctx` holds a context we own until dav1d_close.
        let res = unsafe { dav1d_open(Some(NonNull::from(&mut ctx)), Some(NonNull::from(&mut s))) };
        match ctx {
            Some(ctx) if res.0 == 0 => Ok(Av1Decoder {
                ctx,
                frame_delay: delay.0 as u32,
            }),
            _ => Err(VideoError::Init(format!(
                "dav1d_open failed (error {})",
                res.0
            ))),
        }
    }

    /// Most frames that may go in before their picture comes out.
    pub fn frame_delay(&self) -> u32 {
        self.frame_delay
    }

    /// Decodes one temporal unit (one WebM/MP4/IVF frame; `pts` is passed
    /// through to its picture) and returns the pictures that became ready:
    /// with frame threading usually those of earlier calls.
    pub fn decode(&mut self, data: &[u8], pts: i64) -> Result<Vec<Picture>, VideoError> {
        let mut out = Vec::new();
        if data.is_empty() {
            return Ok(out);
        }
        if data.len() > MAX_FRAME_BYTES {
            return Err(VideoError::Decode("frame too large".into()));
        }
        let mut d = Data(Dav1dData::default());
        // SAFETY: `d.0` is writable; on success it owns a fresh buffer of
        // `data.len()` bytes whose address is returned.
        let buf = unsafe { dav1d_data_create(Some(NonNull::from(&mut d.0)), data.len()) };
        if buf.is_null() {
            return Err(VideoError::Decode("out of memory".into()));
        }
        // SAFETY: `buf` points at `data.len()` writable bytes owned by `d`,
        // which cannot overlap the caller's `data`.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
        d.0.m.timestamp = pts;

        // dav1d's documented loop: send (EAGAIN = take pictures first),
        // take at most one picture per round, until the data is consumed.
        for _ in 0..MAX_ROUNDS {
            // SAFETY: `ctx` is an open context; `d.0` is valid data that
            // rav1d takes over (resetting it) when it consumes it.
            let res = unsafe { dav1d_send_data(Some(self.ctx), Some(NonNull::from(&mut d.0))) };
            if res.0 < 0 && res.0 != EAGAIN {
                return Err(decode_err("sending data", res.0));
            }
            if let Some(p) = self.get_picture()? {
                out.push(p);
            }
            if d.0.sz == 0 {
                return Ok(out);
            }
        }
        Err(VideoError::Decode("decoder made no progress".into()))
    }

    /// End of stream: waits for and returns the pictures still inside the
    /// decoder.
    pub fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        let mut out = Vec::new();
        // Two EAGAINs in a row: rav1d drains on the second call without
        // new data.
        let mut empty = 0;
        for _ in 0..MAX_ROUNDS {
            match self.get_picture()? {
                Some(p) => {
                    out.push(p);
                    empty = 0;
                }
                None => {
                    empty += 1;
                    if empty == 2 {
                        return Ok(out);
                    }
                }
            }
        }
        Err(VideoError::Decode("decoder made no progress".into()))
    }

    /// Forgets all data and pictures inside the decoder (after a seek; the
    /// next data should start with a key frame or sequence header).
    pub fn flush(&mut self) {
        // SAFETY: `ctx` is an open context.
        unsafe { dav1d_flush(self.ctx) };
    }

    /// One picture, if one is ready.
    fn get_picture(&mut self) -> Result<Option<Picture>, VideoError> {
        let mut pic = MaybeUninit::<Dav1dPicture>::uninit();
        // SAFETY: `ctx` is an open context; dav1d_get_picture always writes
        // a complete Dav1dPicture (empty unless it returns 0).
        let (res, mut pic) = unsafe {
            let res = dav1d_get_picture(
                Some(self.ctx),
                Some(NonNull::new_unchecked(pic.as_mut_ptr())),
            );
            (res, pic.assume_init())
        };
        let result = if res.0 == 0 {
            // SAFETY: on success the picture's planes, strides, parameters
            // and sequence header are valid until dav1d_picture_unref below.
            unsafe { copy_out(&pic) }.map(Some)
        } else if res.0 == EAGAIN {
            Ok(None)
        } else {
            Err(decode_err("decoding", res.0))
        };
        // SAFETY: `pic` was written by dav1d_get_picture; unref releases it
        // (and does nothing for an empty picture).
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut pic))) };
        result
    }
}

/// Copies a decoded picture.
///
/// # Safety
///
/// `pic` must be a picture returned by a successful dav1d_get_picture and
/// not unreferenced yet.
unsafe fn copy_out(pic: &Dav1dPicture) -> Result<Picture, VideoError> {
    let chroma = match pic.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 => Chroma::Mono,
        DAV1D_PIXEL_LAYOUT_I420 => Chroma::Cs420,
        DAV1D_PIXEL_LAYOUT_I422 => Chroma::Cs422,
        DAV1D_PIXEL_LAYOUT_I444 => Chroma::Cs444,
        _ => return Err(VideoError::Decode("unknown pixel layout".into())),
    };
    let cicp = match pic.seq_hdr {
        Some(h) => {
            // SAFETY: the sequence header lives as long as the picture.
            let h = unsafe { h.as_ref() };
            Cicp {
                primaries: u8::try_from(h.pri).unwrap_or(2),
                transfer: u8::try_from(h.trc).unwrap_or(2),
                matrix: u8::try_from(h.mtrx).unwrap_or(2),
                full_range: h.color_range != 0,
            }
        }
        None => Cicp::UNSPECIFIED,
    };
    let (Ok(width), Ok(height), Ok(bit_depth)) = (
        u32::try_from(pic.p.w),
        u32::try_from(pic.p.h),
        u32::try_from(pic.p.bpc),
    ) else {
        return Err(VideoError::Decode("invalid picture parameters".into()));
    };
    let plane = |i: usize, stride: isize| RawPlane {
        ptr: pic.data[i].map_or(std::ptr::null(), |p| p.as_ptr().cast_const().cast()),
        stride,
    };
    let raw = RawPicture {
        width,
        height,
        bit_depth,
        high: bit_depth > 8,
        chroma,
        planes: [
            plane(0, pic.stride[0]),
            plane(1, pic.stride[1]),
            plane(2, pic.stride[1]),
        ],
        pts: pic.m.timestamp,
        cicp,
    };
    // SAFETY: dav1d's planes hold the picture's rows (luma `h` rows of
    // `stride[0]` bytes, chroma rows of `stride[1]` bytes for the layout's
    // subsampled height), valid until the picture is unreferenced, which
    // the caller does after this returns.
    unsafe { copy_picture(&raw) }
}

impl Drop for Av1Decoder {
    fn drop(&mut self) {
        let mut ctx = Some(self.ctx);
        // SAFETY: `ctx` came from dav1d_open and is closed exactly once;
        // dav1d_close joins the worker threads.
        unsafe { dav1d_close(Some(NonNull::from(&mut ctx))) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoders_open_and_close() {
        for threads in [0, 1, 2, 8, 1000] {
            let d = Av1Decoder::new(threads).unwrap();
            assert!((2..=MAX_FRAME_DELAY).contains(&d.frame_delay()), "{d:?}");
        }
    }

    #[test]
    fn empty_stream_drains_nothing() {
        let mut d = Av1Decoder::new(2).unwrap();
        assert!(d.decode(&[], 0).unwrap().is_empty());
        assert!(d.drain().unwrap().is_empty());
        d.flush();
    }
}
