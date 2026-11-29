//! Media Foundation decoder probe (Windows).
//!
//! `mfplat.dll` is loaded at run time with `LoadLibraryExW` (System32
//! only) and its functions are resolved with `GetProcAddress`: a static
//! import would keep the browser from starting on Windows N editions,
//! which lack Media Foundation unless the Media Feature Pack is installed,
//! and is refused by `packaging/windows/check-imports.ps1`. Only COM
//! interface types and constants come from the `windows` crate (no
//! imports); `CoInitializeEx`, `CoUninitialize` and `CoTaskMemFree` are in
//! `ole32.dll`, which every Windows has.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFAudioFormat_AAC,
    MFAudioFormat_Float, MFAudioFormat_PCM, MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_LITE,
    MFT_CATEGORY_AUDIO_DECODER, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_I420, MFVideoFormat_IYUV, MFVideoFormat_NV12,
    MFVideoFormat_P010, MFVideoFormat_VP90, MFVideoFormat_YUY2, MFVideoFormat_YV12,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, HRESULT, PCSTR, PWSTR, s, w};

use crate::{DecoderInfo, OsCodec, ProbeError, ProbeStage};

type MfStartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type MfShutdownFn = unsafe extern "system" fn() -> HRESULT;
type MftEnumExFn = unsafe extern "system" fn(
    GUID,
    MFT_ENUM_FLAG,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
type MfCreateMediaTypeFn = unsafe extern "system" fn(*mut Option<IMFMediaType>) -> HRESULT;
type MfCreateSampleFn = unsafe extern "system" fn(*mut Option<IMFSample>) -> HRESULT;
type MfCreateMemoryBufferFn =
    unsafe extern "system" fn(u32, *mut Option<IMFMediaBuffer>) -> HRESULT;

/// The `mfplat.dll` functions we call (the library stays loaded).
pub(crate) struct Mfplat {
    startup: MfStartupFn,
    shutdown: MfShutdownFn,
    enum_ex: MftEnumExFn,
    create_media_type: MfCreateMediaTypeFn,
    create_sample: MfCreateSampleFn,
    create_memory_buffer: MfCreateMemoryBufferFn,
}

impl Mfplat {
    /// `MFCreateMediaType`.
    pub(crate) fn media_type(&self) -> windows::core::Result<IMFMediaType> {
        let mut mt = None;
        // SAFETY: resolved `MFCreateMediaType`; valid out-pointer.
        let hr = unsafe { (self.create_media_type)(&mut mt) };
        hr.ok()?;
        mt.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))
    }

    /// `MFCreateSample`.
    pub(crate) fn sample(&self) -> windows::core::Result<IMFSample> {
        let mut s = None;
        // SAFETY: resolved `MFCreateSample`; valid out-pointer.
        let hr = unsafe { (self.create_sample)(&mut s) };
        hr.ok()?;
        s.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))
    }

    /// `MFCreateMemoryBuffer` of `len` bytes.
    pub(crate) fn memory_buffer(&self, len: u32) -> windows::core::Result<IMFMediaBuffer> {
        let mut b = None;
        // SAFETY: resolved `MFCreateMemoryBuffer`; valid out-pointer.
        let hr = unsafe { (self.create_memory_buffer)(len, &mut b) };
        hr.ok()?;
        b.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))
    }
}

fn err(stage: ProbeStage, code: i32) -> ProbeError {
    ProbeError { stage, code }
}

/// Media Foundation for the decoders: loaded, started once for the
/// process and never shut down, with the process's multithreaded
/// apartment kept alive (`CoIncrementMTAUsage`), so the decoders' threads
/// need no COM initialization of their own (they are in the implicit MTA)
/// and decoders may be dropped on any thread.
pub(crate) fn platform() -> Result<&'static Mfplat, ProbeError> {
    static STARTED: OnceLock<Result<&'static Mfplat, ProbeError>> = OnceLock::new();
    *STARTED.get_or_init(|| {
        // SAFETY: plain call; the cookie is never released (the MTA lives
        // as long as the process).
        unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }
            .map_err(|e| err(ProbeStage::ComInit, e.code().0))?;
        let lib = mfplat()?;
        // SAFETY: resolved `MFStartup`; the MTA exists. Never balanced by
        // `MFShutdown`: decoders may live until the process exits.
        let hr = unsafe { (lib.startup)(MF_VERSION, MFSTARTUP_LITE) };
        if hr.is_err() {
            return Err(err(ProbeStage::Startup, hr.0));
        }
        Ok(lib)
    })
}

pub(crate) fn mfplat() -> Result<&'static Mfplat, ProbeError> {
    static LIB: OnceLock<Result<Mfplat, ProbeError>> = OnceLock::new();
    LIB.get_or_init(load_mfplat).as_ref().map_err(|e| *e)
}

fn load_mfplat() -> Result<Mfplat, ProbeError> {
    // SAFETY: a NUL-terminated wide string literal; System32 only, so no
    // DLL planted in the current directory or on PATH can be loaded.
    let module = unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| err(ProbeStage::LoadLibrary, e.code().0))?;
    let symbol = |name: PCSTR| {
        // SAFETY: `module` is a loaded library that is never freed;
        // `name` is a NUL-terminated string literal.
        unsafe { GetProcAddress(module, name) }.ok_or(err(ProbeStage::Exports, 0))
    };
    let startup = symbol(s!("MFStartup"))?;
    let shutdown = symbol(s!("MFShutdown"))?;
    let enum_ex = symbol(s!("MFTEnumEx"))?;
    let create_media_type = symbol(s!("MFCreateMediaType"))?;
    let create_sample = symbol(s!("MFCreateSample"))?;
    let create_memory_buffer = symbol(s!("MFCreateMemoryBuffer"))?;
    // SAFETY: the exported functions have exactly these signatures
    // (mfapi.h: `MFStartup(ULONG, DWORD)`, `MFShutdown(void)`,
    // `MFTEnumEx(GUID, UINT32, const MFT_REGISTER_TYPE_INFO*, const
    // MFT_REGISTER_TYPE_INFO*, IMFActivate***, UINT32*)`,
    // `MFCreateMediaType(IMFMediaType**)`, `MFCreateSample(IMFSample**)`,
    // `MFCreateMemoryBuffer(DWORD, IMFMediaBuffer**)`, all `STDAPI` =
    // stdcall/system); `Option<IMFActivate>` and the other `Option<I...>`
    // have the layout of a nullable interface pointer.
    unsafe {
        Ok(Mfplat {
            startup: std::mem::transmute::<unsafe extern "system" fn() -> isize, MfStartupFn>(
                startup,
            ),
            shutdown: std::mem::transmute::<unsafe extern "system" fn() -> isize, MfShutdownFn>(
                shutdown,
            ),
            enum_ex: std::mem::transmute::<unsafe extern "system" fn() -> isize, MftEnumExFn>(
                enum_ex,
            ),
            create_media_type: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MfCreateMediaTypeFn,
            >(create_media_type),
            create_sample: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MfCreateSampleFn,
            >(create_sample),
            create_memory_buffer: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MfCreateMemoryBufferFn,
            >(create_memory_buffer),
        })
    }
}

/// COM initialized on this thread (multithreaded apartment) until dropped.
struct Com {
    uninit: bool,
    /// COM is initialized per thread: keeps `Com` from being `Send`.
    _thread: std::marker::PhantomData<*const ()>,
}

impl Com {
    fn init() -> Result<Com, ProbeError> {
        // SAFETY: plain call; balanced by `CoUninitialize` in `drop` when it
        // succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Com {
                uninit: true,
                _thread: std::marker::PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // The thread is already in a single-threaded apartment: Media
            // Foundation works there too.
            Ok(Com {
                uninit: false,
                _thread: std::marker::PhantomData,
            })
        } else {
            Err(err(ProbeStage::ComInit, hr.0))
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.uninit {
            // SAFETY: balances the successful `CoInitializeEx` of `init` on
            // this thread (`Com` is neither `Send` nor shared).
            unsafe { CoUninitialize() };
        }
    }
}

/// Media Foundation started until dropped (`MFStartup` is reference
/// counted per process).
struct Started(&'static Mfplat);

impl Started {
    fn start(lib: &'static Mfplat) -> Result<Started, ProbeError> {
        // SAFETY: resolved `MFStartup`; COM is initialized on this thread.
        let hr = unsafe { (lib.startup)(MF_VERSION, MFSTARTUP_LITE) };
        if hr.is_err() {
            return Err(err(ProbeStage::Startup, hr.0));
        }
        Ok(Started(lib))
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: balances the successful `MFStartup` of `start`.
        let _ = unsafe { (self.0.shutdown)() };
    }
}

/// The decoder category and input subtype of `codec`.
pub(crate) fn input_of(codec: OsCodec) -> (GUID, GUID, GUID) {
    match codec {
        OsCodec::H264 => (
            MFT_CATEGORY_VIDEO_DECODER,
            MFMediaType_Video,
            MFVideoFormat_H264,
        ),
        OsCodec::Hevc => (
            MFT_CATEGORY_VIDEO_DECODER,
            MFMediaType_Video,
            MFVideoFormat_HEVC,
        ),
        OsCodec::Vp9 => (
            MFT_CATEGORY_VIDEO_DECODER,
            MFMediaType_Video,
            MFVideoFormat_VP90,
        ),
        OsCodec::Av1 => (
            MFT_CATEGORY_VIDEO_DECODER,
            MFMediaType_Video,
            MFVideoFormat_AV1,
        ),
        OsCodec::Aac => (
            MFT_CATEGORY_AUDIO_DECODER,
            MFMediaType_Audio,
            MFAudioFormat_AAC,
        ),
    }
}

pub(crate) fn format_name(subtype: &GUID) -> String {
    let known = [
        (MFVideoFormat_NV12, "NV12"),
        (MFVideoFormat_I420, "I420"),
        (MFVideoFormat_IYUV, "IYUV"),
        (MFVideoFormat_YV12, "YV12"),
        (MFVideoFormat_P010, "P010"),
        (MFVideoFormat_YUY2, "YUY2"),
        (MFAudioFormat_Float, "f32"),
        (MFAudioFormat_PCM, "s16"),
    ];
    if let Some((_, name)) = known.iter().find(|(g, _)| g == subtype) {
        return (*name).to_owned();
    }
    // Other FOURCC subtypes: the code in the first field.
    let fourcc = subtype.data1.to_le_bytes();
    if fourcc.iter().all(u8::is_ascii_graphic) {
        fourcc.iter().map(|&b| char::from(b)).collect()
    } else {
        format!("{subtype:?}")
    }
}

/// Lists the decoders of `category` for `input` (the array is freed; the
/// activation objects are returned owned).
pub(crate) fn enumerate(
    lib: &Mfplat,
    category: GUID,
    input: &MFT_REGISTER_TYPE_INFO,
    flags: MFT_ENUM_FLAG,
) -> Result<Vec<IMFActivate>, ProbeError> {
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: resolved `MFTEnumEx`; valid pointers to an input type and to
    // the two out-parameters; a null output type means "any".
    let hr = unsafe {
        (lib.enum_ex)(
            category,
            flags,
            input,
            std::ptr::null(),
            &mut array,
            &mut count,
        )
    };
    if hr.is_err() {
        return Err(err(ProbeStage::Enumerate, hr.0));
    }
    let mut out = Vec::new();
    if !array.is_null() {
        for i in 0..count as usize {
            // SAFETY: `MFTEnumEx` returned an array of `count` interface
            // pointers; reading each one once takes over its reference.
            if let Some(activate) = unsafe { array.add(i).read() } {
                out.push(activate);
            }
        }
        // SAFETY: the array was allocated by `MFTEnumEx` with
        // `CoTaskMemAlloc`; its elements were moved out above.
        unsafe { CoTaskMemFree(Some(array as *const c_void)) };
    }
    Ok(out)
}

/// Lists the transforms of `category` that produce `output` (any input;
/// encoders, WebRTC v3).
pub(crate) fn enumerate_output(
    lib: &Mfplat,
    category: GUID,
    output: &MFT_REGISTER_TYPE_INFO,
    flags: MFT_ENUM_FLAG,
) -> Result<Vec<IMFActivate>, ProbeError> {
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: resolved `MFTEnumEx`; a null input type means "any"; valid
    // pointers to the output type and the out-parameters.
    let hr = unsafe {
        (lib.enum_ex)(
            category,
            flags,
            std::ptr::null(),
            output,
            &mut array,
            &mut count,
        )
    };
    if hr.is_err() {
        return Err(err(ProbeStage::Enumerate, hr.0));
    }
    let mut out = Vec::new();
    if !array.is_null() {
        for i in 0..count as usize {
            // SAFETY: as in `enumerate`.
            if let Some(activate) = unsafe { array.add(i).read() } {
                out.push(activate);
            }
        }
        // SAFETY: as in `enumerate`.
        unsafe { CoTaskMemFree(Some(array as *const c_void)) };
    }
    Ok(out)
}

pub(crate) fn friendly_name(activate: &IMFActivate) -> String {
    let mut name = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: valid out-pointers; on success the string is allocated with
    // `CoTaskMemAlloc` and freed below.
    if unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len) }
        .is_err()
        || name.is_null()
    {
        return String::from("(unnamed decoder)");
    }
    // SAFETY: a NUL-terminated wide string returned by Media Foundation.
    let text = unsafe { name.to_string() }.unwrap_or_default();
    // SAFETY: allocated by `GetAllocatedString` (CoTaskMemAlloc).
    unsafe { CoTaskMemFree(Some(name.0 as *const c_void)) };
    text
}

/// A minimal input type for `codec`.
fn input_type(lib: &Mfplat, codec: OsCodec) -> Result<IMFMediaType, ProbeError> {
    let (_, major, subtype) = input_of(codec);
    let mut mt = None;
    // SAFETY: resolved `MFCreateMediaType`; valid out-pointer.
    let hr = unsafe { (lib.create_media_type)(&mut mt) };
    let mt = match (hr.is_ok(), mt) {
        (true, Some(mt)) => mt,
        _ => return Err(err(ProbeStage::MediaType, hr.0)),
    };
    let fail = |e: windows::core::Error| err(ProbeStage::MediaType, e.code().0);
    // SAFETY: attribute setters of a live media type with valid GUID
    // pointers and values.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &major).map_err(fail)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(fail)?;
        if codec.is_video() {
            mt.SetUINT64(&MF_MT_FRAME_SIZE, (1280u64 << 32) | 720)
                .map_err(fail)?;
        } else {
            // Raw AAC-LC, 44.1 kHz stereo: HEAACWAVEINFO's fields after
            // WAVEFORMATEX (payload type 0, profile 0xFE = unknown,
            // struct type 0, reserved) followed by the AudioSpecificConfig.
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 44_100)
                .map_err(fail)?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).map_err(fail)?;
            mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(fail)?;
            let user_data = [0, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x12, 0x10];
            mt.SetBlob(&MF_MT_USER_DATA, &user_data).map_err(fail)?;
        }
    }
    Ok(mt)
}

/// Activates one decoder and checks it accepts `codec`.
fn try_decoder(
    lib: &Mfplat,
    activate: &IMFActivate,
    codec: OsCodec,
    hardware: bool,
) -> Result<DecoderInfo, ProbeError> {
    let name = friendly_name(activate);
    // SAFETY: a live activation object; the transform is released when
    // dropped, and the object shut down below.
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|e| err(ProbeStage::Activate, e.code().0))?;
    let result = (|| {
        if hardware {
            // Hardware decoders are asynchronous transforms, locked until
            // the client says it handles asynchronous processing.
            // SAFETY: attribute store of a live transform.
            if let Ok(attributes) = unsafe { transform.GetAttributes() } {
                // SAFETY: valid GUID pointer.
                let _ = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
            }
        }
        let mt = input_type(lib, codec)?;
        // SAFETY: stream 0 of a live transform, a live media type.
        unsafe { transform.SetInputType(0, &mt, 0) }
            .map_err(|e| err(ProbeStage::InputType, e.code().0))?;
        let mut outputs = Vec::new();
        for index in 0..64 {
            // SAFETY: stream 0 of a live transform; the error ends the list.
            let Ok(t) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
                break;
            };
            // SAFETY: valid GUID pointer.
            if let Ok(subtype) = unsafe { t.GetGUID(&MF_MT_SUBTYPE) } {
                let name = format_name(&subtype);
                if !outputs.contains(&name) {
                    outputs.push(name);
                }
            }
        }
        if outputs.is_empty() {
            return Err(err(ProbeStage::OutputType, 0));
        }
        Ok(DecoderInfo {
            codec,
            name: name.clone(),
            hardware,
            outputs,
        })
    })();
    drop(transform);
    // SAFETY: releases the object `ActivateObject` created.
    let _ = unsafe { activate.ShutdownObject() };
    result
}

pub(crate) fn probe(codec: OsCodec, kinds: &[bool]) -> Result<DecoderInfo, ProbeError> {
    let _com = Com::init()?;
    let lib = mfplat()?;
    let _started = Started::start(lib)?;
    let (category, major, subtype) = input_of(codec);
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: subtype,
    };
    let software = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    let hardware = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let mut last = err(ProbeStage::NoDecoder, 0);
    for &is_hardware in kinds {
        let flags = if is_hardware { hardware } else { software };
        let decoders = match enumerate(lib, category, &input, flags) {
            Ok(d) => d,
            Err(e) => {
                last = e;
                continue;
            }
        };
        for activate in &decoders {
            match try_decoder(lib, activate, codec, is_hardware) {
                Ok(info) => return Ok(info),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}
