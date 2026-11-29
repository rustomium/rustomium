//! The system's FFmpeg as the OS decoder on Linux (docs/design-media.md
//! §3.1, milestone M4): H.264, HEVC and AAC through `libavcodec`, which is
//! loaded with `dlopen` at run time, as Firefox does. Nothing links against
//! FFmpeg and nothing of it is shipped: without it (or with a build that
//! lacks the patented decoders, like Fedora's `ffmpeg-free`) these codecs
//! are simply unsupported, and `canPlayType` & co. say so.
//!
//! **Version tolerance.** FFmpeg 4.x to 8.x (`libavcodec.so.58` to `.62`)
//! are accepted. Only the parts of the ABI that have not moved in that
//! range are used, all checked against the headers of 4.4, 5.1, 6.1, 7.1
//! and 8.0:
//!
//! - functions that exist in all of them (the send/receive API);
//! - the leading fields of `AVFrame` (`data`, `linesize`, `extended_data`,
//!   `width`, `height`, `nb_samples`, `format`, and `pts` at byte 136),
//!   `AVPacket` (`pts`, `data`, `size`, `flags`), `AVCodecParameters`
//!   (`extradata`, `extradata_size`) and `AVCodec` (`name`);
//! - everything else through `AVOption`s by name (`threads`, `ar`,
//!   `color_range`, ...), and pixel and sample formats by name, since the
//!   enum values of 10-bit formats changed between 4.x and 5.x.
//!
//! **Sandbox.** The media process loads the libraries before it locks
//! itself down ([`preload`]); its Landlock rules allow reading `/usr` and
//! `/lib` anyway, so a later load works too. Decoding needs no system call
//! the strict seccomp policy forbids (threads, memory, reading
//! `/sys/devices/system/cpu`). Hardware decoding (VA-API) would need
//! `/dev/dri` and its `ioctl`s, which the media sandbox refuses, so FFmpeg
//! decodes in software only.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;

use crate::video::{Chroma, Cicp, Picture, RawPicture, RawPlane, VideoError, copy_picture};
use crate::{OsCodec, ProbeStage};

/// Largest access unit or audio frame accepted.
const MAX_INPUT_BYTES: usize = 64 << 20;
/// Most frames taken out per call (a decoder never holds more than ~16).
const MAX_OUTPUTS_PER_CALL: usize = 64;
/// `AV_INPUT_BUFFER_PADDING_SIZE` (64 since FFmpeg 4.0).
const PADDING: usize = 64;
/// `AVERROR(EAGAIN)` on Linux.
const EAGAIN: c_int = -libc::EAGAIN;
/// `AVERROR_EOF`: `-MKTAG('E','O','F',' ')`.
const EOF: c_int = -0x2046_4F45;
/// `AV_NOPTS_VALUE`.
const NOPTS: i64 = i64::MIN;
/// `AV_PKT_FLAG_KEY`.
const PKT_FLAG_KEY: c_int = 1;
/// `AV_LOG_QUIET`, `AV_LOG_ERROR`.
const LOG_QUIET: c_int = -8;
const LOG_ERROR: c_int = 16;

// Field offsets (bytes) that are the same in FFmpeg 4.4 to 8.0 on 64-bit
// targets (the module is only built there); checked with offsetof against
// each version's headers (x86_64).
/// `AVFrame`: `uint8_t *data[8]`, `int linesize[8]`, `uint8_t **extended_data`,
/// `int width, height, nb_samples, format`, ..., `int64_t pts`.
const FRAME_DATA: usize = 0;
const FRAME_LINESIZE: usize = 64;
const FRAME_EXTENDED_DATA: usize = 96;
const FRAME_WIDTH: usize = 104;
const FRAME_HEIGHT: usize = 108;
const FRAME_NB_SAMPLES: usize = 112;
const FRAME_FORMAT: usize = 116;
const FRAME_PTS: usize = 136;
/// `AVPacket`: `AVBufferRef *buf`, `int64_t pts, dts`, `uint8_t *data`,
/// `int size, stream_index, flags`.
const PKT_PTS: usize = 8;
const PKT_DATA: usize = 24;
const PKT_FLAGS: usize = 40;
/// `AVCodecParameters`: `codec_type`, `codec_id`, `codec_tag`,
/// `uint8_t *extradata`, `int extradata_size`.
const PAR_EXTRADATA: usize = 16;
const PAR_EXTRADATA_SIZE: usize = 24;

/// `AVChannelLayout` (FFmpeg 5.1+): order, nb_channels, a 64-bit union, a
/// pointer.
#[repr(C)]
struct ChannelLayout {
    order: c_int,
    nb_channels: c_int,
    mask: u64,
    opaque: *mut c_void,
}

type Obj = c_void;

/// The FFmpeg functions we call, resolved once.
struct Api {
    /// `libavcodec.so.N` that was loaded.
    library: String,
    /// `avcodec_version()` as `major.minor.micro`.
    version: String,
    find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> *const Obj,
    alloc_context3: unsafe extern "C" fn(*const Obj) -> *mut Obj,
    free_context: unsafe extern "C" fn(*mut *mut Obj),
    parameters_alloc: unsafe extern "C" fn() -> *mut Obj,
    parameters_free: unsafe extern "C" fn(*mut *mut Obj),
    parameters_from_context: unsafe extern "C" fn(*mut Obj, *const Obj) -> c_int,
    parameters_to_context: unsafe extern "C" fn(*mut Obj, *const Obj) -> c_int,
    open2: unsafe extern "C" fn(*mut Obj, *const Obj, *mut *mut Obj) -> c_int,
    send_packet: unsafe extern "C" fn(*mut Obj, *const Obj) -> c_int,
    receive_frame: unsafe extern "C" fn(*mut Obj, *mut Obj) -> c_int,
    flush_buffers: unsafe extern "C" fn(*mut Obj),
    packet_alloc: unsafe extern "C" fn() -> *mut Obj,
    packet_free: unsafe extern "C" fn(*mut *mut Obj),
    new_packet: unsafe extern "C" fn(*mut Obj, c_int) -> c_int,
    packet_unref: unsafe extern "C" fn(*mut Obj),
    frame_alloc: unsafe extern "C" fn() -> *mut Obj,
    frame_free: unsafe extern "C" fn(*mut *mut Obj),
    frame_unref: unsafe extern "C" fn(*mut Obj),
    mallocz: unsafe extern "C" fn(usize) -> *mut c_void,
    opt_set: unsafe extern "C" fn(*mut Obj, *const c_char, *const c_char, c_int) -> c_int,
    opt_set_int: unsafe extern "C" fn(*mut Obj, *const c_char, i64, c_int) -> c_int,
    opt_get_int: unsafe extern "C" fn(*mut Obj, *const c_char, c_int, *mut i64) -> c_int,
    /// FFmpeg 5.1+.
    opt_get_chlayout:
        Option<unsafe extern "C" fn(*mut Obj, *const c_char, c_int, *mut ChannelLayout) -> c_int>,
    channel_layout_uninit: Option<unsafe extern "C" fn(*mut ChannelLayout)>,
    pix_fmt_name: unsafe extern "C" fn(c_int) -> *const c_char,
    sample_fmt_name: unsafe extern "C" fn(c_int) -> *const c_char,
    strerror: unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int,
}

/// Why FFmpeg is not usable.
#[derive(Debug, Clone)]
pub(crate) struct LoadError {
    pub(crate) stage: ProbeStage,
    pub(crate) message: String,
}

/// `(libavcodec, libavutil)` major versions we know, newest first.
const VERSIONS: [(u32, u32); 5] = [(62, 60), (61, 59), (60, 58), (59, 57), (58, 56)];

/// Turns FFmpeg off (as if it were not installed), for tests and users.
pub(crate) const DISABLE_ENV: &str = "RUSTOMIUM_NO_FFMPEG";
/// Lets FFmpeg print its errors to stderr (otherwise it is quiet).
const LOG_ENV: &str = "RUSTOMIUM_FFMPEG_LOG";

static API: OnceLock<Result<Api, LoadError>> = OnceLock::new();

fn api() -> Result<&'static Api, LoadError> {
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// Loads FFmpeg now (the media process calls it before entering its
/// sandbox). Returns the library's name and version, or why not.
pub(crate) fn preload() -> Result<String, String> {
    api()
        .map(|a| format!("{} ({})", a.library, a.version))
        .map_err(|e| e.message)
}

/// `dlopen(name, RTLD_NOW | RTLD_LOCAL)`; the handle is never closed.
fn open_library(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    // SAFETY: a NUL-terminated name; dlopen runs the library's
    // initializers, which for FFmpeg and its dependencies have no
    // preconditions.
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!h.is_null()).then_some(h)
}

fn symbol(lib: *mut c_void, name: &str) -> Result<*mut c_void, LoadError> {
    let c = CString::new(name).expect("symbol names have no NUL");
    // SAFETY: a handle from dlopen that is never closed; NUL-terminated name.
    let p = unsafe { libc::dlsym(lib, c.as_ptr()) };
    if p.is_null() {
        Err(LoadError {
            stage: ProbeStage::Exports,
            message: format!("FFmpeg lacks {name}"),
        })
    } else {
        Ok(p)
    }
}

/// A symbol as a function pointer of type `F`.
///
/// # Safety
///
/// `F` must be an `unsafe extern "C" fn` type matching the symbol's C
/// signature.
unsafe fn function<F: Copy>(p: *mut c_void) -> F {
    const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
    // SAFETY: function and data pointers have the same size and
    // representation on every platform dlopen exists on (checked above);
    // the caller guarantees the type.
    unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) }
}

fn load() -> Result<Api, LoadError> {
    if std::env::var_os(DISABLE_ENV).is_some() {
        return Err(LoadError {
            stage: ProbeStage::LoadLibrary,
            message: format!("FFmpeg is turned off ({DISABLE_ENV})"),
        });
    }
    let mut found = None;
    for (codec, util) in VERSIONS {
        let codec_name = format!("libavcodec.so.{codec}");
        if let Some(c) = open_library(&codec_name)
            && let Some(u) = open_library(&format!("libavutil.so.{util}"))
        {
            found = Some((c, u, codec_name, codec, util));
            break;
        }
    }
    let Some((c, u, library, codec_major, util_major)) = found else {
        return Err(LoadError {
            stage: ProbeStage::LoadLibrary,
            message: "FFmpeg (libavcodec.so.58 to .62) is not installed".into(),
        });
    };
    macro_rules! f {
        ($lib:expr, $name:literal) => {{
            let p = symbol($lib, $name)?;
            // SAFETY: the symbol has this C signature in every FFmpeg
            // version we load (4.x to 8.x).
            unsafe { function(p) }
        }};
    }
    let avcodec_version: unsafe extern "C" fn() -> u32 = f!(c, "avcodec_version");
    let avutil_version: unsafe extern "C" fn() -> u32 = f!(u, "avutil_version");
    // SAFETY: plain getters without arguments.
    let (cv, uv) = unsafe { (avcodec_version(), avutil_version()) };
    if cv >> 16 != codec_major || uv >> 16 != util_major {
        return Err(LoadError {
            stage: ProbeStage::Exports,
            message: format!(
                "{library} reports version {} with libavutil {}",
                cv >> 16,
                uv >> 16
            ),
        });
    }
    let optional = |name: &str| symbol(u, name).ok();
    let opt_get_chlayout = optional("av_opt_get_chlayout").map(|p| {
        // SAFETY: as in `f!` (FFmpeg 5.1+ signature).
        unsafe {
            std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut Obj, *const c_char, c_int, *mut ChannelLayout) -> c_int,
            >(p)
        }
    });
    let channel_layout_uninit = optional("av_channel_layout_uninit").map(|p| {
        // SAFETY: as in `f!` (FFmpeg 5.1+ signature).
        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut ChannelLayout)>(p) }
    });
    let log_set_level: unsafe extern "C" fn(c_int) = f!(u, "av_log_set_level");
    let level = if std::env::var_os(LOG_ENV).is_some() {
        LOG_ERROR
    } else {
        LOG_QUIET
    };
    // SAFETY: sets a global integer.
    unsafe { log_set_level(level) };
    Ok(Api {
        library,
        version: format!("{}.{}.{}", cv >> 16, (cv >> 8) & 0xFF, cv & 0xFF),
        find_decoder_by_name: f!(c, "avcodec_find_decoder_by_name"),
        alloc_context3: f!(c, "avcodec_alloc_context3"),
        free_context: f!(c, "avcodec_free_context"),
        parameters_alloc: f!(c, "avcodec_parameters_alloc"),
        parameters_free: f!(c, "avcodec_parameters_free"),
        parameters_from_context: f!(c, "avcodec_parameters_from_context"),
        parameters_to_context: f!(c, "avcodec_parameters_to_context"),
        open2: f!(c, "avcodec_open2"),
        send_packet: f!(c, "avcodec_send_packet"),
        receive_frame: f!(c, "avcodec_receive_frame"),
        flush_buffers: f!(c, "avcodec_flush_buffers"),
        packet_alloc: f!(c, "av_packet_alloc"),
        packet_free: f!(c, "av_packet_free"),
        new_packet: f!(c, "av_new_packet"),
        packet_unref: f!(c, "av_packet_unref"),
        frame_alloc: f!(u, "av_frame_alloc"),
        frame_free: f!(u, "av_frame_free"),
        frame_unref: f!(u, "av_frame_unref"),
        mallocz: f!(u, "av_mallocz"),
        opt_set: f!(u, "av_opt_set"),
        opt_set_int: f!(u, "av_opt_set_int"),
        opt_get_int: f!(u, "av_opt_get_int"),
        opt_get_chlayout,
        channel_layout_uninit,
        pix_fmt_name: f!(u, "av_get_pix_fmt_name"),
        sample_fmt_name: f!(u, "av_get_sample_fmt_name"),
        strerror: f!(u, "av_strerror"),
    })
}

impl Api {
    fn error_text(&self, code: c_int) -> String {
        let mut buf = [0 as c_char; 128];
        // SAFETY: writes at most `buf.len()` bytes, NUL-terminated.
        let r = unsafe { (self.strerror)(code, buf.as_mut_ptr(), buf.len()) };
        if r < 0 {
            return format!("FFmpeg error {code}");
        }
        // SAFETY: NUL-terminated by av_strerror within `buf`.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Decoder names to try for a codec (FFmpeg's own first).
fn decoder_names(codec: OsCodec) -> &'static [&'static str] {
    match codec {
        OsCodec::H264 => &["h264", "libopenh264"],
        OsCodec::Hevc => &["hevc"],
        OsCodec::Aac => &["aac", "libfdk_aac"],
        // The bundled libvpx and rav1d decode these.
        OsCodec::Vp9 | OsCodec::Av1 => &[],
    }
}

fn c_str(s: &str) -> CString {
    CString::new(s).expect("no NUL in option names")
}

/// An open `AVCodecContext` with its packet and frame.
struct Context {
    api: &'static Api,
    ctx: *mut Obj,
    packet: *mut Obj,
    frame: *mut Obj,
    /// The decoder's FFmpeg name (`h264`, `aac`, ...).
    name: String,
    /// After a drain: the decoder must be flushed before new input.
    drained: bool,
}

// SAFETY: an FFmpeg codec context may be used from any thread as long as
// one thread at a time does (`&mut self` everywhere).
unsafe impl Send for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: each pointer came from its allocator (or is null, which
        // the free functions accept) and is freed exactly once.
        unsafe {
            (self.api.frame_free)(&mut self.frame);
            (self.api.packet_free)(&mut self.packet);
            (self.api.free_context)(&mut self.ctx);
        }
    }
}

/// How a context is set up.
struct Setup<'a> {
    extradata: Option<&'a [u8]>,
    threads: u32,
    /// Slice threads only (no frame-threading delay), for live streams.
    low_latency: bool,
}

impl Context {
    fn open(codec: OsCodec, setup: &Setup<'_>) -> Result<Context, LoadError> {
        let api = api()?;
        let err = |stage, message: String| LoadError { stage, message };
        let mut decoder = std::ptr::null();
        let mut name = String::new();
        for n in decoder_names(codec) {
            let c = c_str(n);
            // SAFETY: NUL-terminated name; returns a static AVCodec or null.
            decoder = unsafe { (api.find_decoder_by_name)(c.as_ptr()) };
            if !decoder.is_null() {
                name = (*n).to_owned();
                break;
            }
        }
        if decoder.is_null() {
            return Err(err(
                if decoder_names(codec).is_empty() {
                    ProbeStage::Unsupported
                } else {
                    ProbeStage::NoDecoder
                },
                format!("{} has no {codec:?} decoder", api.library),
            ));
        }
        // SAFETY: allocators without preconditions (null on failure).
        let (ctx, packet, frame) = unsafe {
            (
                (api.alloc_context3)(decoder),
                (api.packet_alloc)(),
                (api.frame_alloc)(),
            )
        };
        let mut c = Context {
            api,
            ctx,
            packet,
            frame,
            name,
            drained: false,
        };
        if ctx.is_null() || packet.is_null() || frame.is_null() {
            return Err(err(ProbeStage::Activate, "out of memory".into()));
        }
        if let Some(extra) = setup.extradata {
            c.set_extradata(extra)
                .map_err(|m| err(ProbeStage::MediaType, m))?;
        }
        let threads = c_str("threads");
        // SAFETY: a live context; a known option of AVCodecContext.
        unsafe { (api.opt_set_int)(ctx, threads.as_ptr(), i64::from(setup.threads.max(1)), 0) };
        if setup.low_latency {
            let (k, v) = (c_str("thread_type"), c_str("slice"));
            // SAFETY: as above; a known flags option and value.
            unsafe { (api.opt_set)(ctx, k.as_ptr(), v.as_ptr(), 0) };
        }
        // SAFETY: a live context and the decoder it was allocated for; no
        // options dictionary.
        let r = unsafe { (api.open2)(ctx, decoder, std::ptr::null_mut()) };
        if r < 0 {
            return Err(err(
                ProbeStage::InputType,
                format!("cannot open {}: {}", c.name, api.error_text(r)),
            ));
        }
        Ok(c)
    }

    /// Gives the (not yet opened) context `extra` as its extradata, going
    /// through `AVCodecParameters`, whose `extradata` fields have a stable
    /// offset (unlike `AVCodecContext`'s).
    fn set_extradata(&mut self, extra: &[u8]) -> Result<(), String> {
        let api = self.api;
        if extra.len() > 1 << 20 {
            return Err("codec configuration too large".into());
        }
        // SAFETY: allocator without preconditions.
        let mut par = unsafe { (api.parameters_alloc)() };
        if par.is_null() {
            return Err("out of memory".into());
        }
        // SAFETY: a live parameters struct and context. The buffer is
        // av_mallocz'ed with FFmpeg's padding and owned by `par` (freed by
        // avcodec_parameters_free); avcodec_parameters_to_context copies it.
        let r = unsafe {
            let mut r = (api.parameters_from_context)(par, self.ctx);
            if r >= 0 {
                let buf = (api.mallocz)(extra.len() + PADDING).cast::<u8>();
                if buf.is_null() {
                    r = -libc::ENOMEM;
                } else {
                    std::ptr::copy_nonoverlapping(extra.as_ptr(), buf, extra.len());
                    let base = par.cast::<u8>();
                    base.add(PAR_EXTRADATA)
                        .cast::<*mut u8>()
                        .write_unaligned(buf);
                    base.add(PAR_EXTRADATA_SIZE)
                        .cast::<c_int>()
                        .write_unaligned(extra.len() as c_int);
                    r = (api.parameters_to_context)(self.ctx, par);
                }
            }
            (api.parameters_free)(&mut par);
            r
        };
        if r < 0 {
            return Err(api.error_text(r));
        }
        Ok(())
    }

    /// Sends one packet (`None`: end of stream). `Ok(false)`: the decoder
    /// is full, take its output first.
    fn send(&mut self, input: Option<(&[u8], i64, bool)>) -> Result<bool, String> {
        let api = self.api;
        if self.drained {
            // SAFETY: a live, opened context.
            unsafe { (api.flush_buffers)(self.ctx) };
            self.drained = false;
        }
        let r = match input {
            None => {
                self.drained = true;
                // SAFETY: a null packet starts draining.
                unsafe { (api.send_packet)(self.ctx, std::ptr::null()) }
            }
            Some((data, pts, key)) => {
                if data.len() > MAX_INPUT_BYTES {
                    return Err("frame too large".into());
                }
                let p = self.packet;
                // SAFETY: a live packet; av_new_packet allocates `len` bytes
                // plus zeroed padding and points `data` at them; the fields
                // written have the same offsets in every version loaded.
                unsafe {
                    let r = (api.new_packet)(p, data.len() as c_int);
                    if r < 0 {
                        return Err(api.error_text(r));
                    }
                    let base = p.cast::<u8>();
                    let dst = base.add(PKT_DATA).cast::<*mut u8>().read_unaligned();
                    std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
                    base.add(PKT_PTS).cast::<i64>().write_unaligned(pts);
                    if key {
                        let flags = base.add(PKT_FLAGS).cast::<c_int>();
                        flags.write_unaligned(flags.read_unaligned() | PKT_FLAG_KEY);
                    }
                    let r = (api.send_packet)(self.ctx, p);
                    (api.packet_unref)(p);
                    r
                }
            }
        };
        match r {
            0 => Ok(true),
            EAGAIN => Ok(false),
            // Draining twice.
            EOF if input.is_none() => Ok(true),
            r => Err(api.error_text(r)),
        }
    }

    /// Takes the next frame into `self.frame`; `false` if there is none.
    fn receive(&mut self) -> Result<bool, String> {
        // SAFETY: a live context and frame (unreferenced by the call).
        let r = unsafe { (self.api.receive_frame)(self.ctx, self.frame) };
        match r {
            0 => Ok(true),
            EAGAIN | EOF => Ok(false),
            r => Err(self.api.error_text(r)),
        }
    }

    /// Sends `input`, then hands every frame that came out to `each`.
    fn decode_with(
        &mut self,
        input: Option<(&[u8], i64, bool)>,
        mut each: impl FnMut(&Context) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut sent = self.send(input)?;
        for _ in 0..MAX_OUTPUTS_PER_CALL {
            if !self.receive()? {
                if sent {
                    return Ok(());
                }
                sent = self.send(input)?;
                if !sent {
                    return Err(format!("{}: input not accepted", self.name));
                }
                continue;
            }
            let r = each(self);
            // SAFETY: a live frame; drops its buffers.
            unsafe { (self.api.frame_unref)(self.frame) };
            r?;
        }
        if !sent {
            return Err(format!("{}: input not accepted", self.name));
        }
        Ok(())
    }

    fn flush(&mut self) {
        // SAFETY: a live, opened context.
        unsafe { (self.api.flush_buffers)(self.ctx) };
        self.drained = false;
    }

    /// An integer `AVOption` of the context (`None` if unknown).
    fn option(&self, name: &str) -> Option<i64> {
        let n = c_str(name);
        let mut v = 0i64;
        // SAFETY: a live context; valid out-pointer.
        let r = unsafe { (self.api.opt_get_int)(self.ctx, n.as_ptr(), 0, &mut v) };
        (r >= 0).then_some(v)
    }

    /// The context's channel count.
    fn channels(&self) -> Option<u32> {
        if let (Some(get), Some(uninit)) =
            (self.api.opt_get_chlayout, self.api.channel_layout_uninit)
        {
            let mut l = ChannelLayout {
                order: 0,
                nb_channels: 0,
                mask: 0,
                opaque: std::ptr::null_mut(),
            };
            let n = c_str("ch_layout");
            // SAFETY: a live context; `l` is an AVChannelLayout (5.1+ layout)
            // that av_opt_get_chlayout fills and we uninit.
            let r = unsafe { get(self.ctx, n.as_ptr(), 0, &mut l) };
            if r >= 0 {
                let ch = l.nb_channels;
                // SAFETY: filled by av_opt_get_chlayout.
                unsafe { uninit(&mut l) };
                if ch > 0 {
                    return Some(ch as u32);
                }
            }
        }
        self.option("ac")
            .filter(|&c| c > 0)
            .and_then(|c| u32::try_from(c).ok())
    }

    /// Reads a stable field of the current frame.
    ///
    /// # Safety
    ///
    /// `offset` must be one of the `FRAME_*` offsets with `T` its type.
    unsafe fn frame_field<T: Copy>(&self, offset: usize) -> T {
        // SAFETY: a live AVFrame is larger than every offset used; the
        // caller picks a field of type `T`.
        unsafe {
            self.frame
                .cast::<u8>()
                .add(offset)
                .cast::<T>()
                .read_unaligned()
        }
    }

    fn frame_pts(&self) -> i64 {
        // SAFETY: `pts` is an int64_t at FRAME_PTS.
        let pts: i64 = unsafe { self.frame_field(FRAME_PTS) };
        if pts == NOPTS { 0 } else { pts }
    }
}

/// How a pixel format (by FFmpeg name) maps to a [`Picture`]:
/// `(chroma, bit depth, full range)`.
fn pixel_format(name: &str) -> Option<(Chroma, u32, bool)> {
    Some(match name {
        "yuv420p" => (Chroma::Cs420, 8, false),
        "yuvj420p" => (Chroma::Cs420, 8, true),
        "yuv422p" => (Chroma::Cs422, 8, false),
        "yuvj422p" => (Chroma::Cs422, 8, true),
        "yuv444p" => (Chroma::Cs444, 8, false),
        "yuvj444p" => (Chroma::Cs444, 8, true),
        "gray" => (Chroma::Mono, 8, false),
        "yuv420p10le" => (Chroma::Cs420, 10, false),
        "yuv422p10le" => (Chroma::Cs422, 10, false),
        "yuv444p10le" => (Chroma::Cs444, 10, false),
        "gray10le" => (Chroma::Mono, 10, false),
        "yuv420p12le" => (Chroma::Cs420, 12, false),
        "yuv422p12le" => (Chroma::Cs422, 12, false),
        "yuv444p12le" => (Chroma::Cs444, 12, false),
        "gray12le" => (Chroma::Mono, 12, false),
        _ => return None,
    })
}

fn name_of(f: unsafe extern "C" fn(c_int) -> *const c_char, v: c_int) -> String {
    // SAFETY: returns a static string or null for unknown values.
    let p = unsafe { f(v) };
    // SAFETY: null or NUL-terminated static string.
    unsafe { crate::video::c_message(p) }.unwrap_or_else(|| format!("#{v}"))
}

fn code_point(v: Option<i64>) -> u8 {
    v.and_then(|v| u8::try_from(v).ok()).unwrap_or(2)
}

/// An FFmpeg H.264/HEVC decoder.
pub(crate) struct VideoDecoder {
    c: Context,
    label: String,
}

impl VideoDecoder {
    pub(crate) fn new(codec: OsCodec, low_latency: bool) -> Result<VideoDecoder, String> {
        if !codec.is_video() {
            return Err(format!("{codec:?} is not a video codec"));
        }
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let c = Context::open(
            codec,
            &Setup {
                extradata: None,
                threads: if low_latency {
                    cores.min(4)
                } else {
                    cores.min(8)
                },
                low_latency,
            },
        )
        .map_err(|e| e.message)?;
        let label = format!("FFmpeg {} ({})", c.name, c.api.version);
        Ok(VideoDecoder { c, label })
    }

    pub(crate) fn name(&self) -> &str {
        &self.label
    }

    fn picture(c: &Context) -> Result<Picture, String> {
        // SAFETY: the stable leading fields of a frame just received.
        let (data, linesize, width, height, format) = unsafe {
            (
                c.frame_field::<[*const u8; 8]>(FRAME_DATA),
                c.frame_field::<[c_int; 8]>(FRAME_LINESIZE),
                c.frame_field::<c_int>(FRAME_WIDTH),
                c.frame_field::<c_int>(FRAME_HEIGHT),
                c.frame_field::<c_int>(FRAME_FORMAT),
            )
        };
        let fmt = name_of(c.api.pix_fmt_name, format);
        let Some((chroma, bit_depth, full)) = pixel_format(&fmt) else {
            return Err(format!("unsupported pixel format {fmt}"));
        };
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            return Err("negative frame size".into());
        };
        let plane = |i: usize| RawPlane {
            ptr: data[i],
            stride: linesize[i] as isize,
        };
        let raw = RawPicture {
            width,
            height,
            bit_depth,
            high: bit_depth > 8,
            chroma,
            planes: [plane(0), plane(1), plane(2)],
            pts: c.frame_pts(),
            cicp: Cicp {
                primaries: code_point(c.option("color_primaries")),
                transfer: code_point(c.option("color_trc")),
                matrix: code_point(c.option("colorspace")),
                // AVCOL_RANGE_JPEG = 2.
                full_range: full || c.option("color_range") == Some(2),
            },
        };
        // SAFETY: FFmpeg's planar frames hold `height` (chroma: the
        // subsampled height, rounded up) rows of `linesize` bytes per plane
        // for this pixel format, each with at least `width * bytes per
        // sample` bytes; the frame stays referenced until after the copy.
        unsafe { copy_picture(&raw) }.map_err(|e| e.to_string())
    }

    pub(crate) fn decode(
        &mut self,
        data: &[u8],
        pts: i64,
        keyframe: bool,
    ) -> Result<Vec<Picture>, VideoError> {
        let mut out = Vec::new();
        if data.is_empty() {
            return Ok(out);
        }
        self.c
            .decode_with(Some((data, pts, keyframe)), |c| {
                out.push(Self::picture(c)?);
                Ok(())
            })
            .map_err(VideoError::Decode)?;
        Ok(out)
    }

    pub(crate) fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        let mut out = Vec::new();
        self.c
            .decode_with(None, |c| {
                out.push(Self::picture(c)?);
                Ok(())
            })
            .map_err(VideoError::Decode)?;
        Ok(out)
    }

    pub(crate) fn flush(&mut self) {
        self.c.flush();
    }
}

/// An FFmpeg AAC decoder producing interleaved `f32` in the format
/// announced at creation.
pub(crate) struct AudioDecoder {
    c: Context,
    rate: u32,
    channels: u32,
    scratch: Vec<f32>,
}

impl AudioDecoder {
    pub(crate) fn new_aac(asc: &[u8], rate: u32, channels: u32) -> Result<AudioDecoder, String> {
        if asc.is_empty() || asc.len() > 64 {
            return Err("invalid AudioSpecificConfig".into());
        }
        if rate == 0 || rate > 384_000 || channels == 0 || channels > 8 {
            return Err("invalid AAC rate or channel count".into());
        }
        let c = Context::open(
            OsCodec::Aac,
            &Setup {
                extradata: Some(asc),
                threads: 1,
                low_latency: false,
            },
        )
        .map_err(|e| e.message)?;
        // HE-AAC v2 (object type 29): parametric stereo makes a mono core
        // stereo, as the OS decoders on other systems output it.
        let ps = asc[0] >> 3 == 29;
        let channels = if ps && channels == 1 { 2 } else { channels };
        Ok(AudioDecoder {
            c,
            rate,
            channels,
            scratch: Vec::new(),
        })
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn channels(&self) -> u32 {
        self.channels
    }

    /// Appends the current frame's samples to `scratch` (interleaved);
    /// returns its rate and channels.
    fn samples(c: &Context, scratch: &mut Vec<f32>) -> Result<(u32, u32), String> {
        // SAFETY: the stable leading fields of a frame just received.
        let (extended, samples, format) = unsafe {
            (
                c.frame_field::<*const *const u8>(FRAME_EXTENDED_DATA),
                c.frame_field::<c_int>(FRAME_NB_SAMPLES),
                c.frame_field::<c_int>(FRAME_FORMAT),
            )
        };
        let rate = c
            .option("ar")
            .and_then(|r| u32::try_from(r).ok())
            .filter(|&r| r > 0 && r <= 384_000)
            .ok_or("unknown output rate")?;
        let channels = c
            .channels()
            .filter(|&c| c <= 8)
            .ok_or("unknown output channels")?;
        let n = usize::try_from(samples)
            .ok()
            .filter(|&n| n <= 1 << 16)
            .ok_or("bad sample count")?;
        if extended.is_null() || n == 0 {
            return Ok((rate, channels));
        }
        let fmt = name_of(c.api.sample_fmt_name, format);
        let (size, planar) = match fmt.as_str() {
            "flt" | "s32" => (4, false),
            "fltp" | "s32p" => (4, true),
            "s16" => (2, false),
            "s16p" => (2, true),
            _ => return Err(format!("unsupported sample format {fmt}")),
        };
        let ch = channels as usize;
        let convert = |b: &[u8]| -> f32 {
            match fmt.as_bytes()[1] {
                b'l' => f32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
                b'3' => i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
                _ => f32::from(i16::from_ne_bytes([b[0], b[1]])) / 32_768.0,
            }
        };
        let start = scratch.len();
        scratch.resize(start + n * ch, 0.0);
        let out = &mut scratch[start..];
        let planes = if planar { ch } else { 1 };
        for p in 0..planes {
            // SAFETY: `extended_data` has one pointer per channel for planar
            // formats (one for packed ones), each to `nb_samples` samples
            // (packed: times the channel count) of `size` bytes; the frame
            // stays referenced during the copy.
            let bytes = unsafe {
                let ptr = extended.add(p).read();
                if ptr.is_null() {
                    return Err("missing audio plane".into());
                }
                std::slice::from_raw_parts(ptr, n * size * if planar { 1 } else { ch })
            };
            for (i, s) in bytes.chunks_exact(size).enumerate() {
                let idx = if planar { i * ch + p } else { i };
                out[idx] = convert(s);
            }
        }
        Ok((rate, channels))
    }

    pub(crate) fn decode(
        &mut self,
        data: &[u8],
        pts_us: i64,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let (want_rate, want_channels) = (self.rate, self.channels);
        let scratch = &mut self.scratch;
        self.c.decode_with(Some((data, pts_us, true)), |c| {
            scratch.clear();
            let (rate, channels) = Self::samples(c, scratch)?;
            adapt(scratch, (rate, channels), (want_rate, want_channels), out)
        })
    }

    pub(crate) fn flush(&mut self) {
        self.c.flush();
    }
}

/// Appends `samples` (interleaved, format `from`) to `out` in format `to`.
/// The ASC may not say what the decoder will output (implicit SBR doubles
/// the rate, implicit PS makes mono stereo), so the two simple cases are
/// converted: channel up/down-mixing between mono and stereo (or dropping
/// extra channels) and a factor 2 in rate.
fn adapt(
    samples: &[f32],
    from: (u32, u32),
    to: (u32, u32),
    out: &mut Vec<f32>,
) -> Result<(), String> {
    let (fc, tc) = (from.1 as usize, to.1 as usize);
    if fc == 0 {
        return Ok(());
    }
    let frames = samples.len() / fc;
    let mut frame = vec![0.0f32; tc];
    let mut mixed = Vec::with_capacity(frames * tc);
    for f in samples.chunks_exact(fc) {
        if fc == tc {
            mixed.extend_from_slice(f);
            continue;
        }
        if fc == 1 {
            frame.fill(f[0]);
        } else if tc == 1 {
            frame[0] = (f[0] + f[1]) * 0.5;
        } else {
            for (i, s) in frame.iter_mut().enumerate() {
                *s = f.get(i).copied().unwrap_or(0.0);
            }
        }
        mixed.extend_from_slice(&frame);
    }
    match (from.0, to.0) {
        (a, b) if a == b => out.extend_from_slice(&mixed),
        (a, b) if a == 2 * b => {
            for pair in mixed.chunks_exact(2 * tc) {
                for i in 0..tc {
                    out.push((pair[i] + pair[tc + i]) * 0.5);
                }
            }
        }
        (a, b) if 2 * a == b => {
            for (k, f) in mixed.chunks_exact(tc).enumerate() {
                let next = mixed.get((k + 1) * tc..(k + 2) * tc).unwrap_or(f);
                out.extend_from_slice(f);
                out.extend(f.iter().zip(next).map(|(x, y)| (x + y) * 0.5));
            }
        }
        (a, b) => return Err(format!("the audio rate changed from {b} to {a} Hz")),
    }
    Ok(())
}

/// The OS decoder probe on Linux: can FFmpeg decode `codec`?
pub(crate) fn probe(
    codec: OsCodec,
    hardware: &[bool],
) -> Result<crate::DecoderInfo, crate::ProbeError> {
    let fail = |stage| crate::ProbeError { stage, code: 0 };
    if !hardware.contains(&false) || decoder_names(codec).is_empty() {
        // No hardware decoding (VA-API is out of the media sandbox's reach),
        // and VP9/AV1 are bundled.
        return Err(fail(ProbeStage::Unsupported));
    }
    let c = Context::open(
        codec,
        &Setup {
            extradata: None,
            threads: 1,
            low_latency: false,
        },
    )
    .map_err(|e| fail(e.stage))?;
    Ok(crate::DecoderInfo {
        codec,
        name: format!("FFmpeg {} ({}, {})", c.name, c.api.library, c.api.version),
        hardware: false,
        outputs: vec![if codec.is_video() { "I420" } else { "f32" }.to_owned()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_formats_by_name() {
        assert_eq!(pixel_format("yuv420p"), Some((Chroma::Cs420, 8, false)));
        assert_eq!(pixel_format("yuvj420p"), Some((Chroma::Cs420, 8, true)));
        assert_eq!(
            pixel_format("yuv420p10le"),
            Some((Chroma::Cs420, 10, false))
        );
        assert_eq!(pixel_format("nv12"), None);
        assert_eq!(pixel_format("vaapi"), None);
    }

    #[test]
    fn offsets_match_the_headers() {
        // offsetof() in FFmpeg 4.4, 5.1, 6.1, 7.1 and 8.0 (x86_64).
        assert_eq!(
            (
                FRAME_LINESIZE,
                FRAME_EXTENDED_DATA,
                FRAME_WIDTH,
                FRAME_FORMAT
            ),
            (64, 96, 104, 116)
        );
        assert_eq!((FRAME_HEIGHT, FRAME_NB_SAMPLES), (108, 112));
        assert_eq!((PKT_PTS, PKT_DATA, PKT_FLAGS), (8, 24, 40));
        assert_eq!((PAR_EXTRADATA, PAR_EXTRADATA_SIZE), (16, 24));
        assert_eq!(size_of::<ChannelLayout>(), 24);
    }

    #[test]
    fn audio_is_adapted_to_the_announced_format() {
        let mut out = Vec::new();
        adapt(&[0.5, 0.25], (44_100, 1), (44_100, 2), &mut out).unwrap();
        assert_eq!(out, [0.5, 0.5, 0.25, 0.25]);
        out.clear();
        adapt(&[1.0, 0.0, 0.5, 0.5], (48_000, 2), (48_000, 1), &mut out).unwrap();
        assert_eq!(out, [0.5, 0.5]);
        out.clear();
        adapt(&[1.0, 0.0, 0.0, 1.0], (44_100, 1), (22_050, 1), &mut out).unwrap();
        assert_eq!(out, [0.5, 0.5]);
        out.clear();
        adapt(&[0.0, 1.0], (22_050, 1), (44_100, 1), &mut out).unwrap();
        assert_eq!(out, [0.0, 0.5, 1.0, 1.0]);
        assert!(adapt(&[0.0], (32_000, 1), (44_100, 1), &mut out).is_err());
    }

    #[test]
    fn loading_reports_a_result() {
        // Machines without FFmpeg report why; none may crash.
        match preload() {
            Ok(v) => eprintln!("FFmpeg: {v}"),
            Err(e) => eprintln!("no FFmpeg: {e}"),
        }
    }
}
