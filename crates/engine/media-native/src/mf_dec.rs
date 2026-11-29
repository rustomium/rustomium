//! Media Foundation decoders (Windows, milestone M4): H.264 / HEVC video
//! and AAC audio through the system's decoder transforms (MFTs), used
//! synchronously and in software (no D3D device manager: decoded frames
//! are in system memory; DXVA is milestone M6).
//!
//! The decoders are created and used on the media process's decoder
//! threads. [`crate::mf::platform`] keeps the multithreaded apartment
//! alive for the process, so those threads are in the implicit MTA and
//! need no `CoInitializeEx` of their own; Microsoft's decoder MFTs are
//! free-threaded (registered `ThreadingModel = Both`), so a decoder may
//! also be dropped on another thread.
//!
//! Everything a decoder hands back (media types, buffer lengths, strides,
//! frame sizes, apertures) is checked before a byte is read; a decoder
//! that reports something inconsistent produces an error, never undefined
//! behaviour.

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MFAudioFormat_Float, MFSampleExtension_CleanPoint, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoFormat_I420,
    MFVideoFormat_IYUV, MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoFormat_YV12,
};
use windows::core::{GUID, Interface};

use crate::mf::{Mfplat, enumerate, friendly_name, input_of, platform};
use crate::video::{Chroma, Cicp, MAX_DIMENSION, Picture, VideoError};
use crate::{OsCodec, ProbeError};

/// Largest compressed input accepted (a 4K H.264 IDR frame is a few MB).
pub(crate) const MAX_INPUT_BYTES: usize = 64 << 20;
/// Most outputs taken from one call (a guard against a transform that
/// never asks for more input).
const MAX_OUTPUTS_PER_CALL: usize = 64;
/// Output buffer for audio when the decoder does not say (2048 frames ×
/// 8 channels × f32, twice: HE-AAC doubles the frames).
const AUDIO_OUTPUT_BYTES: u32 = 2 * 2048 * 8 * 4;

pub(crate) fn hr_text(context: &str, e: &windows::core::Error) -> String {
    format!("{context} failed ({:#010x})", e.code().0 as u32)
}

fn probe_text(e: ProbeError) -> String {
    e.to_string()
}

/// Copies `data` into a new sample with time `pts_us`.
pub(crate) fn input_sample(
    lib: &Mfplat,
    data: &[u8],
    pts_us: i64,
    keyframe: bool,
) -> windows::core::Result<IMFSample> {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let buffer = lib.memory_buffer(len.max(1))?;
    let mut ptr = std::ptr::null_mut();
    let mut max = 0u32;
    // SAFETY: a live buffer; valid out-pointers. Locked until `Unlock`.
    unsafe { buffer.Lock(&mut ptr, Some(&mut max), None) }?;
    if ptr.is_null() || (max as usize) < data.len() {
        // SAFETY: balances the successful `Lock`.
        let _ = unsafe { buffer.Unlock() };
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_UNEXPECTED,
        ));
    }
    // SAFETY: the locked buffer has at least `max >= data.len()` writable
    // bytes at `ptr`, which do not overlap `data`.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
    // SAFETY: balances the `Lock` above; the length fits the buffer.
    unsafe {
        buffer.Unlock()?;
        buffer.SetCurrentLength(data.len() as u32)?;
    }
    let sample = lib.sample()?;
    // SAFETY: live sample and buffer; plain attribute setters.
    unsafe {
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts_us.saturating_mul(10))?;
        if keyframe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
    }
    Ok(sample)
}

/// One locked output buffer's bytes, copied out.
pub(crate) fn sample_bytes(sample: &IMFSample) -> windows::core::Result<(Vec<u8>, Option<usize>)> {
    // SAFETY: a live sample returned by the transform.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
    if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        // SAFETY: a live 2D buffer; valid out-pointers; unlocked below.
        if unsafe { b2.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
            // SAFETY: a live 2D buffer (locked).
            let len = unsafe { b2.GetContiguousLength() };
            let result = match (len, usize::try_from(pitch)) {
                (Ok(len), Ok(pitch)) if !scan0.is_null() && pitch > 0 => {
                    // SAFETY: a locked 2D buffer in its contiguous
                    // (top-down, positive pitch) form holds `len` bytes
                    // starting at the first scan line.
                    let bytes = unsafe { std::slice::from_raw_parts(scan0, len as usize) };
                    Ok((bytes.to_vec(), Some(pitch)))
                }
                _ => Err(windows::core::Error::from_hresult(
                    windows::Win32::Foundation::E_UNEXPECTED,
                )),
            };
            // SAFETY: balances the successful `Lock2D`.
            let _ = unsafe { b2.Unlock2D() };
            return result;
        }
    }
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: a live buffer; valid out-pointers; unlocked below.
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }?;
    let bytes = if ptr.is_null() {
        Vec::new()
    } else {
        // SAFETY: a locked buffer has `len` valid bytes (its current
        // length) at `ptr`.
        unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec()
    };
    // SAFETY: balances the successful `Lock`.
    let _ = unsafe { buffer.Unlock() };
    Ok((bytes, None))
}

/// What `ProcessOutput` produced.
pub(crate) enum Output {
    Sample(IMFSample),
    NeedInput,
    StreamChange,
}

/// A synchronous decoder (or encoder) transform.
pub(crate) struct Transform {
    pub(crate) lib: &'static Mfplat,
    transform: IMFTransform,
    /// The transform allocates its output samples.
    provides: bool,
    /// Bytes of an output sample (when we allocate it).
    out_size: u32,
    /// The decoder's name.
    pub(crate) name: String,
}

impl Transform {
    /// The first software decoder of `codec` that accepts `input`.
    fn create(
        codec: OsCodec,
        input: &dyn Fn(&Mfplat) -> windows::core::Result<IMFMediaType>,
    ) -> Result<Transform, String> {
        let lib = platform().map_err(probe_text)?;
        let (category, major, subtype) = input_of(codec);
        let info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: major,
            guidSubtype: subtype,
        };
        let flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );
        let decoders = enumerate(lib, category, &info, flags).map_err(probe_text)?;
        let mut last = format!("no {codec:?} decoder is installed");
        for activate in decoders {
            let name = friendly_name(&activate);
            // SAFETY: a live activation object; the transform it makes is
            // released when dropped.
            let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    last = hr_text(&format!("{name}: activation"), &e);
                    continue;
                }
            };
            let set = input(lib).and_then(|mt| {
                // SAFETY: stream 0 of a live transform, a live media type.
                unsafe { transform.SetInputType(0, &mt, 0) }
            });
            if let Err(e) = set {
                last = hr_text(&format!("{name}: input type"), &e);
                continue;
            }
            return Ok(Transform {
                lib,
                transform,
                provides: false,
                out_size: 0,
                name,
            });
        }
        Err(last)
    }

    /// Wraps an activated transform (the encoders set their own types).
    pub(crate) fn wrap(lib: &'static Mfplat, transform: IMFTransform, name: String) -> Transform {
        Transform {
            lib,
            transform,
            provides: false,
            out_size: 0,
            name,
        }
    }

    /// The COM object.
    pub(crate) fn raw(&self) -> &IMFTransform {
        &self.transform
    }

    /// Reads the output stream's allocation needs (after the types are set).
    pub(crate) fn read_output_info(&mut self) -> Result<(), String> {
        // SAFETY: stream 0 of a live transform.
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .map_err(|e| hr_text("GetOutputStreamInfo", &e))?;
        self.provides = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        self.out_size = info.cbSize;
        Ok(())
    }

    /// Picks the first available output type `accept` takes (in the
    /// transform's order of preference, then ours), sets it and reads the
    /// output stream's allocation needs.
    fn set_output(
        &mut self,
        rank: &dyn Fn(&IMFMediaType) -> Option<u32>,
    ) -> Result<IMFMediaType, String> {
        let mut best: Option<(u32, IMFMediaType)> = None;
        for index in 0..64 {
            // SAFETY: stream 0 of a live transform; the error ends the list.
            let Ok(t) = (unsafe { self.transform.GetOutputAvailableType(0, index) }) else {
                break;
            };
            if let Some(r) = rank(&t)
                && best.as_ref().is_none_or(|(b, _)| r < *b)
            {
                best = Some((r, t));
            }
        }
        let Some((_, t)) = best else {
            return Err(format!("{}: no usable output format", self.name));
        };
        // SAFETY: stream 0 of a live transform, a type it offered.
        unsafe { self.transform.SetOutputType(0, &t, 0) }
            .map_err(|e| hr_text(&format!("{}: output type", self.name), &e))?;
        // SAFETY: stream 0 of a live transform.
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .map_err(|e| hr_text("GetOutputStreamInfo", &e))?;
        self.provides = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        self.out_size = info.cbSize;
        Ok(t)
    }

    pub(crate) fn message(&self, m: windows::Win32::Media::MediaFoundation::MFT_MESSAGE_TYPE) {
        // SAFETY: a live transform; these messages take no parameter.
        let _ = unsafe { self.transform.ProcessMessage(m, 0) };
    }

    pub(crate) fn start(&self) {
        self.message(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING);
        self.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM);
    }

    /// Gives the transform one sample: `Ok(false)` if it does not accept
    /// input now (outputs must be taken first).
    pub(crate) fn input(&self, sample: &IMFSample) -> Result<bool, String> {
        // SAFETY: stream 0 of a live transform, a live sample (the
        // transform takes its own reference).
        match unsafe { self.transform.ProcessInput(0, sample, 0) } {
            Ok(()) => Ok(true),
            Err(e) if e.code() == MF_E_NOTACCEPTING => Ok(false),
            Err(e) => Err(hr_text(&format!("{}: ProcessInput", self.name), &e)),
        }
    }

    /// Takes one output.
    pub(crate) fn output(&self, min_size: u32) -> Result<Output, String> {
        let mine = if self.provides {
            None
        } else {
            let size = self.out_size.max(min_size).max(1);
            let buffer = self
                .lib
                .memory_buffer(size)
                .map_err(|e| hr_text("MFCreateMemoryBuffer", &e))?;
            let sample = self
                .lib
                .sample()
                .map_err(|e| hr_text("MFCreateSample", &e))?;
            // SAFETY: live sample and buffer.
            unsafe { sample.AddBuffer(&buffer) }.map_err(|e| hr_text("AddBuffer", &e))?;
            Some(sample)
        };
        let mut data = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(mine),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: a live transform; one output buffer description that
        // either holds our sample (one reference, ours) or none for the
        // transform to fill in; both interface slots are taken back below
        // so every reference is released exactly once.
        let result = unsafe { self.transform.ProcessOutput(0, &mut data, &mut status) };
        // SAFETY: the slots hold either what we put there or references
        // the transform handed us; each is taken out once.
        let (sample, events) = unsafe {
            (
                ManuallyDrop::take(&mut data[0].pSample),
                ManuallyDrop::take(&mut data[0].pEvents),
            )
        };
        drop(events);
        match result {
            Ok(()) => {
                if data[0].dwStatus & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32 != 0 {
                    return Ok(Output::StreamChange);
                }
                sample
                    .map(Output::Sample)
                    .ok_or_else(|| format!("{}: no output sample", self.name))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::StreamChange),
            Err(e) => Err(hr_text(&format!("{}: ProcessOutput", self.name), &e)),
        }
    }
}

impl Drop for Transform {
    fn drop(&mut self) {
        self.message(MFT_MESSAGE_NOTIFY_END_OF_STREAM);
        self.message(MFT_MESSAGE_NOTIFY_END_STREAMING);
    }
}

/// A decoded picture's layout in the output buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// Y, then U, then V planes (I420, IYUV).
    I420,
    /// Y, then V, then U planes.
    Yv12,
    /// Y, then interleaved UV.
    Nv12,
    /// 16-bit Y, then interleaved 16-bit UV, samples in the high 10 bits.
    P010,
}

fn layout_of(subtype: &GUID) -> Option<Layout> {
    if *subtype == MFVideoFormat_I420 || *subtype == MFVideoFormat_IYUV {
        Some(Layout::I420)
    } else if *subtype == MFVideoFormat_YV12 {
        Some(Layout::Yv12)
    } else if *subtype == MFVideoFormat_NV12 {
        Some(Layout::Nv12)
    } else if *subtype == MFVideoFormat_P010 {
        Some(Layout::P010)
    } else {
        None
    }
}

/// The current output format of a video decoder.
#[derive(Debug, Clone, Copy)]
struct VideoFormat {
    layout: Layout,
    /// Allocated (coded) size: 1920x1088 for 1080p H.264.
    width: u32,
    height: u32,
    /// Bytes per luma row, if the type says (`MF_MT_DEFAULT_STRIDE`).
    stride: Option<usize>,
    /// The visible area: x, y, width, height.
    crop: (u32, u32, u32, u32),
    cicp: Cicp,
}

fn video_format(t: &IMFMediaType) -> Result<VideoFormat, String> {
    // SAFETY: attribute getters of a live media type with valid pointers.
    let (subtype, size, stride) = unsafe {
        (
            t.GetGUID(&MF_MT_SUBTYPE),
            t.GetUINT64(&MF_MT_FRAME_SIZE),
            t.GetUINT32(&MF_MT_DEFAULT_STRIDE),
        )
    };
    let layout = subtype
        .ok()
        .as_ref()
        .and_then(layout_of)
        .ok_or("unsupported output format")?;
    let size = size.map_err(|e| hr_text("frame size", &e))?;
    let (width, height) = ((size >> 32) as u32, size as u32);
    if width == 0 || height == 0 || width > MAX_DIMENSION + 64 || height > MAX_DIMENSION + 64 {
        return Err(format!("invalid frame size {width}x{height}"));
    }
    // The stride is a signed value stored as UINT32 (negative: bottom-up).
    let stride = stride.ok().and_then(|s| usize::try_from(s as i32).ok());
    let mut area = [0u8; 16];
    let mut len = 0u32;
    // SAFETY: a 16-byte buffer for an `MFVideoArea` blob.
    let crop = if unsafe { t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, Some(&mut len)) }
        .is_ok()
        && len == 16
    {
        let x = i16::from_le_bytes([area[2], area[3]]);
        let y = i16::from_le_bytes([area[6], area[7]]);
        let w = i32::from_le_bytes([area[8], area[9], area[10], area[11]]);
        let h = i32::from_le_bytes([area[12], area[13], area[14], area[15]]);
        // Even offsets (4:2:0), inside the frame.
        let x = (u32::try_from(x).unwrap_or(0) & !1).min(width - 1);
        let y = (u32::try_from(y).unwrap_or(0) & !1).min(height - 1);
        let w = u32::try_from(w).unwrap_or(0).min(width - x);
        let h = u32::try_from(h).unwrap_or(0).min(height - y);
        if w == 0 || h == 0 {
            (0, 0, width, height)
        } else {
            (x, y, w, h)
        }
    } else {
        (0, 0, width, height)
    };
    if crop.2 > MAX_DIMENSION || crop.3 > MAX_DIMENSION {
        return Err("picture too large".into());
    }
    // SAFETY: attribute getters of a live media type.
    let (matrix, range) = unsafe {
        (
            t.GetUINT32(&MF_MT_YUV_MATRIX),
            t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE),
        )
    };
    let matrix = match matrix.unwrap_or(0) {
        1 => 1,     // BT.709
        2 => 6,     // BT.601
        3 => 7,     // SMPTE 240M
        4 | 5 => 9, // BT.2020
        _ => 2,
    };
    Ok(VideoFormat {
        layout,
        width,
        height,
        stride,
        crop,
        cicp: Cicp {
            matrix,
            // MFNominalRange_0_255 = 1.
            full_range: range.ok() == Some(1),
            ..Cicp::UNSPECIFIED
        },
    })
}

/// Copies the visible area of one decoded frame into a [`Picture`].
fn picture(
    bytes: &[u8],
    pitch: Option<usize>,
    f: &VideoFormat,
    pts: i64,
) -> Result<Picture, VideoError> {
    let bad = |m: &str| VideoError::Decode(format!("decoder returned an invalid picture ({m})"));
    let (w, h) = (f.width as usize, f.height as usize);
    let wide = f.layout == Layout::P010;
    let bps = if wide { 2 } else { 1 };
    let stride = pitch.or(f.stride).unwrap_or(w * bps);
    if stride < w * bps {
        return Err(bad("stride shorter than a row"));
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    // Plane offsets and the bytes each needs.
    let luma = stride * h;
    let (chroma_stride, chroma_planes) = match f.layout {
        Layout::I420 | Layout::Yv12 => (stride / 2, 2),
        Layout::Nv12 | Layout::P010 => (stride, 1),
    };
    if chroma_stride < cw * bps * (if chroma_planes == 1 { 2 } else { 1 }) {
        return Err(bad("chroma stride"));
    }
    let need = luma + chroma_planes * chroma_stride * ch;
    if bytes.len() < need {
        return Err(bad("buffer shorter than the frame"));
    }
    let (cx, cy, vw, vh) = (
        f.crop.0 as usize,
        f.crop.1 as usize,
        f.crop.2 as usize,
        f.crop.3 as usize,
    );
    let (vcw, vch) = (vw.div_ceil(2), vh.div_ceil(2));
    let out_bps = bps;
    let mut data = Vec::with_capacity((vw * vh + 2 * vcw * vch) * out_bps);
    // Luma.
    for row in cy..cy + vh {
        let start = row * stride + cx * bps;
        let src = &bytes[start..start + vw * bps];
        if wide {
            for s in src.as_chunks::<2>().0 {
                data.extend_from_slice(&(u16::from_le_bytes(*s) >> 6).to_le_bytes());
            }
        } else {
            data.extend_from_slice(src);
        }
    }
    let (ccx, ccy) = (cx / 2, cy / 2);
    match f.layout {
        Layout::I420 | Layout::Yv12 => {
            let first = luma;
            let second = luma + chroma_stride * ch;
            let (u, v) = if f.layout == Layout::I420 {
                (first, second)
            } else {
                (second, first)
            };
            for base in [u, v] {
                for row in ccy..ccy + vch {
                    let start = base + row * chroma_stride + ccx;
                    data.extend_from_slice(&bytes[start..start + vcw]);
                }
            }
        }
        Layout::Nv12 | Layout::P010 => {
            for plane in 0..2 {
                for row in ccy..ccy + vch {
                    let start = luma + row * chroma_stride + ccx * 2 * bps;
                    let src = &bytes[start..start + vcw * 2 * bps];
                    if wide {
                        for pair in src.as_chunks::<4>().0 {
                            let i = plane * 2;
                            let s = u16::from_le_bytes([pair[i], pair[i + 1]]) >> 6;
                            data.extend_from_slice(&s.to_le_bytes());
                        }
                    } else {
                        data.extend(src.iter().skip(plane).step_by(2));
                    }
                }
            }
        }
    }
    let y_bytes = vw * vh * out_bps;
    let c_bytes = vcw * vch * out_bps;
    debug_assert_eq!(data.len(), y_bytes + 2 * c_bytes);
    Ok(Picture {
        width: vw as u32,
        height: vh as u32,
        bit_depth: if wide { 10 } else { 8 },
        chroma: Chroma::Cs420,
        pts,
        data,
        planes: [
            (0, vw * out_bps),
            (y_bytes, vcw * out_bps),
            (y_bytes + c_bytes, vcw * out_bps),
        ],
        cicp: f.cicp,
    })
}

/// Our preference among the video output formats.
fn video_rank(t: &IMFMediaType) -> Option<u32> {
    // SAFETY: attribute getter of a live media type.
    let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    match layout_of(&subtype)? {
        Layout::I420 => Some(0),
        Layout::Nv12 => Some(1),
        Layout::Yv12 => Some(2),
        Layout::P010 => Some(3),
    }
}

/// A Media Foundation video decoder (H.264, HEVC) taking Annex B access
/// units.
pub(crate) struct VideoDecoder {
    t: Transform,
    format: Option<VideoFormat>,
}

// SAFETY: the transform is a free-threaded COM object in the process's
// multithreaded apartment (kept alive by `platform()`), used only through
// `&mut self`; nothing in it is tied to the creating thread.
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    pub(crate) fn new(codec: OsCodec, width: u32, height: u32) -> Result<VideoDecoder, String> {
        if !codec.is_video() {
            return Err(format!("{codec:?} is not a video codec"));
        }
        let (_, major, subtype) = input_of(codec);
        let input = move |lib: &Mfplat| {
            let mt = lib.media_type()?;
            // SAFETY: attribute setters of a live media type.
            unsafe {
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &major)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                if width > 0 && height > 0 && width <= MAX_DIMENSION && height <= MAX_DIMENSION {
                    mt.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        (u64::from(width) << 32) | u64::from(height),
                    )?;
                }
            }
            Ok(mt)
        };
        let mut t = Transform::create(codec, &input)?;
        // Low-latency mode: pictures come out as soon as their order is
        // known (from the stream's reorder depth) instead of after a
        // pipeline of dozens of frames; without it a paused player at the
        // start of a stream whose SPS has no `max_num_reorder_frames` (CNN's
        // streams: 35 frames) never gets its first picture within the
        // packets it may read ahead.
        // SAFETY: attribute store of a live transform; plain setter.
        if let Ok(attributes) = unsafe { t.transform.GetAttributes() } {
            // SAFETY: valid GUID pointer.
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let mt = t.set_output(&video_rank)?;
        let format = video_format(&mt).ok();
        t.start();
        Ok(VideoDecoder { t, format })
    }

    pub(crate) fn name(&self) -> &str {
        &self.t.name
    }

    /// Takes every output available now.
    fn pull(&mut self, out: &mut Vec<Picture>) -> Result<(), VideoError> {
        let fail = VideoError::Decode;
        for _ in 0..MAX_OUTPUTS_PER_CALL {
            // P010 needs 3 bytes per pixel, the 8-bit formats 1.5.
            let min = self
                .format
                .map_or(0, |f| f.width.saturating_mul(f.height).saturating_mul(3));
            match self.t.output(min).map_err(fail)? {
                Output::NeedInput => return Ok(()),
                Output::StreamChange => {
                    let mt = self.t.set_output(&video_rank).map_err(fail)?;
                    self.format = Some(video_format(&mt).map_err(fail)?);
                }
                Output::Sample(sample) => {
                    let Some(format) = self.format else {
                        return Err(fail("output before the format is known".into()));
                    };
                    // SAFETY: a live sample.
                    let pts = unsafe { sample.GetSampleTime() }.unwrap_or(0) / 10;
                    let (bytes, pitch) =
                        sample_bytes(&sample).map_err(|e| fail(hr_text("reading a frame", &e)))?;
                    out.push(picture(&bytes, pitch, &format, pts)?);
                }
            }
        }
        Ok(())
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
        if data.len() > MAX_INPUT_BYTES {
            return Err(VideoError::Decode("frame too large".into()));
        }
        let sample = input_sample(self.t.lib, data, pts, keyframe)
            .map_err(|e| VideoError::Decode(hr_text("input sample", &e)))?;
        if !self.t.input(&sample).map_err(VideoError::Decode)? {
            self.pull(&mut out)?;
            if !self.t.input(&sample).map_err(VideoError::Decode)? {
                return Err(VideoError::Decode(format!(
                    "{}: input not accepted",
                    self.t.name
                )));
            }
        }
        self.pull(&mut out)?;
        Ok(out)
    }

    pub(crate) fn drain(&mut self) -> Result<Vec<Picture>, VideoError> {
        self.t.message(MFT_MESSAGE_COMMAND_DRAIN);
        let mut out = Vec::new();
        let r = self.pull(&mut out);
        self.t.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM);
        r.map(|()| out)
    }

    pub(crate) fn flush(&mut self) {
        self.t.message(MFT_MESSAGE_COMMAND_FLUSH);
        self.t.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM);
    }
}

/// A Media Foundation AAC decoder (raw AAC frames, as MP4 carries them).
pub(crate) struct AudioDecoder {
    t: Transform,
    rate: u32,
    channels: u32,
}

// SAFETY: as for `VideoDecoder`.
unsafe impl Send for AudioDecoder {}

impl AudioDecoder {
    /// `asc` is the AudioSpecificConfig; `rate`/`channels` what it (or the
    /// container) says, used for the input type.
    pub(crate) fn new_aac(asc: &[u8], rate: u32, channels: u32) -> Result<AudioDecoder, String> {
        if asc.is_empty() || asc.len() > 64 {
            return Err("invalid AudioSpecificConfig".into());
        }
        if rate == 0 || channels == 0 || channels > 8 {
            return Err("invalid AAC rate or channel count".into());
        }
        // HEAACWAVEINFO after WAVEFORMATEX: payload type 0 (raw), profile
        // 0xFE (unknown), structure type 0, reserved; then the ASC.
        let mut user_data = vec![0, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        user_data.extend_from_slice(asc);
        let (_, major, subtype) = input_of(OsCodec::Aac);
        let input = move |lib: &Mfplat| {
            let mt = lib.media_type()?;
            // SAFETY: attribute setters of a live media type.
            unsafe {
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &major)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                mt.SetBlob(&MF_MT_USER_DATA, &user_data)?;
            }
            Ok(mt)
        };
        let mut t = Transform::create(OsCodec::Aac, &input)?;
        let mt = t.set_output(&|t: &IMFMediaType| {
            // SAFETY: attribute getter of a live media type.
            let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
            (subtype == MFAudioFormat_Float).then_some(0)
        })?;
        // SAFETY: attribute getters of a live media type.
        let (rate, channels) = unsafe {
            (
                mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND),
                mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS),
            )
        };
        let (rate, channels) = (rate.unwrap_or(0), channels.unwrap_or(0));
        if rate == 0 || rate > 384_000 || channels == 0 || channels > 8 {
            return Err(format!(
                "unusable output format {rate} Hz, {channels} channels"
            ));
        }
        t.start();
        Ok(AudioDecoder { t, rate, channels })
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn channels(&self) -> u32 {
        self.channels
    }

    fn pull(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        for _ in 0..MAX_OUTPUTS_PER_CALL {
            match self.t.output(AUDIO_OUTPUT_BYTES)? {
                Output::NeedInput => return Ok(()),
                Output::StreamChange => {
                    let mt = self.t.set_output(&|t: &IMFMediaType| {
                        // SAFETY: attribute getter of a live media type.
                        let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
                        (subtype == MFAudioFormat_Float).then_some(0)
                    })?;
                    // SAFETY: attribute getters of a live media type.
                    let (rate, channels) = unsafe {
                        (
                            mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND),
                            mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS),
                        )
                    };
                    if rate.ok() != Some(self.rate) || channels.ok() != Some(self.channels) {
                        return Err("the audio format changed".into());
                    }
                }
                Output::Sample(sample) => {
                    let (bytes, _) =
                        sample_bytes(&sample).map_err(|e| hr_text("reading audio", &e))?;
                    let frame = 4 * self.channels as usize;
                    let whole = bytes.len() / frame * frame;
                    out.extend(
                        bytes[..whole]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b)),
                    );
                }
            }
        }
        Ok(())
    }

    /// Decodes one AAC frame, appending interleaved samples to `out`.
    pub(crate) fn decode(
        &mut self,
        data: &[u8],
        pts_us: i64,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_INPUT_BYTES {
            return Err("AAC frame too large".into());
        }
        let sample = input_sample(self.t.lib, data, pts_us, true)
            .map_err(|e| hr_text("input sample", &e))?;
        if !self.t.input(&sample)? {
            self.pull(out)?;
            if !self.t.input(&sample)? {
                return Err(format!("{}: input not accepted", self.t.name));
            }
        }
        self.pull(out)
    }

    pub(crate) fn flush(&mut self) {
        self.t.message(MFT_MESSAGE_COMMAND_FLUSH);
        self.t.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(layout: Layout, w: u32, h: u32, crop: (u32, u32, u32, u32)) -> VideoFormat {
        VideoFormat {
            layout,
            width: w,
            height: h,
            stride: None,
            crop,
            cicp: Cicp::UNSPECIFIED,
        }
    }

    #[test]
    fn nv12_is_cropped_and_deinterleaved() {
        // 4x4 NV12, stride 4: Y 0..16, then UV pairs (10+i, 20+i).
        let mut buf: Vec<u8> = (0..16).collect();
        for i in 0..4 {
            buf.extend_from_slice(&[10 + i, 20 + i]);
        }
        let p = picture(&buf, None, &format(Layout::Nv12, 4, 4, (2, 2, 2, 2)), 5).unwrap();
        assert_eq!((p.width, p.height, p.pts), (2, 2, 5));
        assert_eq!(p.plane(0), &[10, 11, 14, 15]);
        assert_eq!(p.plane(1), &[13]);
        assert_eq!(p.plane(2), &[23]);
        let full = picture(&buf, None, &format(Layout::Nv12, 4, 4, (0, 0, 4, 4)), 0).unwrap();
        assert_eq!(full.plane(1), &[10, 11, 12, 13]);
        assert_eq!(full.plane(2), &[20, 21, 22, 23]);
    }

    #[test]
    fn i420_and_yv12_planes() {
        // 4x2: Y 8 bytes, U 2, V 2.
        let buf = [0, 1, 2, 3, 4, 5, 6, 7, 50, 51, 60, 61];
        let p = picture(&buf, None, &format(Layout::I420, 4, 2, (0, 0, 4, 2)), 0).unwrap();
        assert_eq!((p.plane(1), p.plane(2)), (&[50, 51][..], &[60, 61][..]));
        let p = picture(&buf, None, &format(Layout::Yv12, 4, 2, (0, 0, 4, 2)), 0).unwrap();
        assert_eq!((p.plane(1), p.plane(2)), (&[60, 61][..], &[50, 51][..]));
    }

    #[test]
    fn p010_keeps_ten_bits() {
        // 2x2 P010: Y = 4 samples, UV = one pair; values in the high bits.
        let v = |x: u16| (x << 6).to_le_bytes();
        let mut buf = Vec::new();
        for x in [1u16, 2, 3, 1023] {
            buf.extend_from_slice(&v(x));
        }
        buf.extend_from_slice(&v(512));
        buf.extend_from_slice(&v(100));
        let p = picture(&buf, None, &format(Layout::P010, 2, 2, (0, 0, 2, 2)), 0).unwrap();
        assert_eq!(p.bit_depth, 10);
        assert_eq!(p.plane(0), &[1, 0, 2, 0, 3, 0, 0xFF, 3]);
        assert_eq!(p.plane(1), &512u16.to_le_bytes());
        assert_eq!(p.plane(2), &100u16.to_le_bytes());
    }

    #[test]
    fn short_buffers_and_strides_are_refused() {
        let buf = [0u8; 20];
        assert!(picture(&buf, None, &format(Layout::Nv12, 4, 4, (0, 0, 4, 4)), 0).is_err());
        assert!(
            picture(
                &[0; 64],
                Some(2),
                &format(Layout::I420, 4, 4, (0, 0, 4, 4)),
                0
            )
            .is_err()
        );
    }
}
