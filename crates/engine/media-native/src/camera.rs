//! Cameras through Media Foundation (Windows, WebRTC v3,
//! docs/design-webrtc.md §13.4): enumeration (`MFEnumDeviceSources`) and
//! capture with a source reader (`MFCreateSourceReaderFromMediaSource`)
//! that converts the camera's format (YUY2, MJPEG, NV12, ...) to NV12,
//! which [`Camera::read`] repacks as I420.
//!
//! `mf.dll` and `mfreadwrite.dll` are loaded at run time from System32,
//! like `mfplat.dll` (see the `mf` module): Windows N editions lack them,
//! and the executables must import only DLLs every Windows has. Used only
//! in the capture process; nothing here parses web content.
//!
//! Elsewhere there are no cameras yet ([`cameras`] is empty).

use std::fmt;

/// A camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    /// The OS's id (the device's symbolic link).
    pub id: String,
    /// The user-visible name.
    pub name: String,
}

/// A capture mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CameraMode {
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// Frames per second (rounded).
    pub fps: u32,
}

/// A captured picture (I420, tightly packed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraFrame {
    /// The planes.
    pub data: Vec<u8>,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
    /// The capture time, µs (the device's clock).
    pub time_us: i64,
}

/// The system's cameras.
pub fn cameras() -> Result<Vec<CameraInfo>, String> {
    #[cfg(windows)]
    {
        imp::cameras()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// An open camera.
pub struct Camera {
    #[cfg(windows)]
    inner: imp::Reader,
    mode: CameraMode,
    modes: Vec<CameraMode>,
}

impl fmt::Debug for Camera {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Camera")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Camera {
    /// Opens camera `id` (empty: the first) in the native mode `choose`
    /// picks from the camera's modes.
    pub fn open(
        id: &str,
        choose: &dyn Fn(&[CameraMode]) -> Option<CameraMode>,
    ) -> Result<Camera, String> {
        #[cfg(windows)]
        {
            let (inner, mode, modes) = imp::Reader::open(id, choose)?;
            Ok(Camera { inner, mode, modes })
        }
        #[cfg(not(windows))]
        {
            let _ = (id, choose);
            Err("no cameras on this platform".into())
        }
    }

    /// The mode it captures in.
    pub fn mode(&self) -> CameraMode {
        self.mode
    }

    /// Every native mode of the camera.
    pub fn modes(&self) -> &[CameraMode] {
        &self.modes
    }

    /// Waits for the next picture (`Ok(None)`: a gap, try again; `Err`:
    /// the camera stopped).
    pub fn read(&mut self) -> Result<Option<CameraFrame>, String> {
        #[cfg(windows)]
        {
            self.inner.read(self.mode)
        }
        #[cfg(not(windows))]
        {
            Err("no cameras on this platform".into())
        }
    }
}

/// Repacks an NV12 picture (`pitch` bytes per row, luma rows then the
/// interleaved chroma rows) as tightly packed I420; `None` if `src` is too
/// short.
pub fn nv12_to_i420(src: &[u8], width: u32, height: u32, pitch: usize) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || pitch < w || w % 2 != 0 || h % 2 != 0 {
        return None;
    }
    let (cw, ch) = (w / 2, h / 2);
    if src.len() < pitch * (h + ch - 1) + w {
        return None;
    }
    let mut out = vec![0u8; w * h + 2 * cw * ch];
    let (y, uv) = out.split_at_mut(w * h);
    let (u, v) = uv.split_at_mut(cw * ch);
    for row in 0..h {
        y[row * w..row * w + w].copy_from_slice(&src[row * pitch..row * pitch + w]);
    }
    for row in 0..ch {
        let s = &src[(h + row) * pitch..(h + row) * pitch + w];
        for x in 0..cw {
            u[row * cw + x] = s[2 * x];
            v[row * cw + x] = s[2 * x + 1];
        }
    }
    Some(out)
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample,
        IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE,
        MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MFMediaType_Video,
        MFVideoFormat_NV12,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{GUID, HRESULT, Interface, PWSTR, s, w};

    use super::{CameraFrame, CameraInfo, CameraMode, nv12_to_i420};

    type CreateAttributesFn = unsafe extern "system" fn(*mut Option<IMFAttributes>, u32) -> HRESULT;
    type EnumDeviceSourcesFn =
        unsafe extern "system" fn(*mut c_void, *mut *mut Option<IMFActivate>, *mut u32) -> HRESULT;
    type CreateReaderFn = unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut Option<IMFSourceReader>,
    ) -> HRESULT;

    struct Lib {
        create_attributes: CreateAttributesFn,
        enum_sources: EnumDeviceSourcesFn,
        create_reader: CreateReaderFn,
    }

    fn lib() -> Result<&'static Lib, String> {
        static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
        LIB.get_or_init(|| {
            crate::mf::platform().map_err(|e| e.to_string())?;
            let load = |name: windows::core::PCWSTR| {
                // SAFETY: a NUL-terminated literal; System32 only.
                unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                    .map_err(|e| format!("cannot load Media Foundation ({e})"))
            };
            let mfplat = load(w!("mfplat.dll"))?;
            let mf = load(w!("mf.dll"))?;
            let readwrite = load(w!("mfreadwrite.dll"))?;
            // SAFETY: loaded libraries that are never freed; NUL-terminated
            // names. The functions have exactly these signatures (mfapi.h,
            // mfidl.h, mfreadwrite.h); interface pointers pass as raw
            // pointers (`Option<I>` is pointer-sized and nullable).
            unsafe {
                let ca = GetProcAddress(mfplat, s!("MFCreateAttributes"))
                    .ok_or("MFCreateAttributes missing")?;
                let es = GetProcAddress(mf, s!("MFEnumDeviceSources"))
                    .ok_or("MFEnumDeviceSources missing")?;
                let cr = GetProcAddress(readwrite, s!("MFCreateSourceReaderFromMediaSource"))
                    .ok_or("MFCreateSourceReaderFromMediaSource missing")?;
                Ok(Lib {
                    create_attributes: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        CreateAttributesFn,
                    >(ca),
                    enum_sources: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        EnumDeviceSourcesFn,
                    >(es),
                    create_reader: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        CreateReaderFn,
                    >(cr),
                })
            }
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    fn hr(context: &str, e: &windows::core::Error) -> String {
        format!("{context} failed ({:#010x})", e.code().0 as u32)
    }

    fn attributes(lib: &Lib, n: u32) -> Result<IMFAttributes, String> {
        let mut a = None;
        // SAFETY: resolved `MFCreateAttributes`; a valid out pointer.
        let r = unsafe { (lib.create_attributes)(&mut a, n) };
        r.ok().map_err(|e| hr("MFCreateAttributes", &e))?;
        a.ok_or_else(|| "MFCreateAttributes returned nothing".into())
    }

    fn string(a: &IMFActivate, key: &GUID) -> String {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        // SAFETY: valid out pointers; the string is CoTaskMemAlloc'ed.
        if unsafe { a.GetAllocatedString(key, &mut p, &mut len) }.is_err() || p.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated wide string from Media Foundation.
        let s = unsafe { p.to_string() }.unwrap_or_default();
        // SAFETY: allocated by GetAllocatedString.
        unsafe { CoTaskMemFree(Some(p.0 as *const c_void)) };
        s
    }

    fn sources() -> Result<Vec<IMFActivate>, String> {
        let lib = lib()?;
        let attrs = attributes(lib, 1)?;
        // SAFETY: a live attribute store; plain setter.
        unsafe {
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
        }
        .map_err(|e| hr("SetGUID", &e))?;
        let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: resolved `MFEnumDeviceSources`; a live attribute store
        // (borrowed for the call) and valid out pointers.
        let r = unsafe { (lib.enum_sources)(attrs.as_raw(), &mut array, &mut count) };
        r.ok().map_err(|e| hr("MFEnumDeviceSources", &e))?;
        let mut out = Vec::new();
        if !array.is_null() {
            for i in 0..count as usize {
                // SAFETY: an array of `count` interface pointers; each is
                // read (its reference taken over) once.
                if let Some(a) = unsafe { array.add(i).read() } {
                    out.push(a);
                }
            }
            // SAFETY: the array was CoTaskMemAlloc'ed by Media Foundation.
            unsafe { CoTaskMemFree(Some(array as *const c_void)) };
        }
        Ok(out)
    }

    pub(super) fn cameras() -> Result<Vec<CameraInfo>, String> {
        Ok(sources()?
            .iter()
            .map(|a| CameraInfo {
                id: string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK),
                name: string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
            })
            .filter(|c| !c.id.is_empty())
            .collect())
    }

    fn mode_of(t: &IMFMediaType) -> Option<CameraMode> {
        // SAFETY: a live media type; plain getters.
        let (size, rate) = unsafe {
            (
                t.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
                t.GetUINT64(&MF_MT_FRAME_RATE).ok(),
            )
        };
        let (w, h) = ((size >> 32) as u32, size as u32);
        let fps = rate
            .map(|r| {
                let (n, d) = ((r >> 32) as u32, (r as u32).max(1));
                (f64::from(n) / f64::from(d)).round() as u32
            })
            .unwrap_or(30);
        (w > 0 && h > 0 && w <= 4096 && h <= 4096 && fps > 0).then_some(CameraMode {
            width: w,
            height: h,
            fps: fps.min(240),
        })
    }

    pub(crate) struct Reader {
        reader: IMFSourceReader,
        source: IMFMediaSource,
        pitch: usize,
    }

    // SAFETY: the source reader is free-threaded (it lives in the MTA the
    // process keeps alive) and used only through `&mut self`.
    unsafe impl Send for Reader {}

    impl Drop for Reader {
        fn drop(&mut self) {
            // SAFETY: a live media source; shutting it down releases the
            // device (the camera light goes off).
            let _ = unsafe { self.source.Shutdown() };
        }
    }

    impl Reader {
        pub(crate) fn open(
            id: &str,
            choose: &dyn Fn(&[CameraMode]) -> Option<CameraMode>,
        ) -> Result<(Reader, CameraMode, Vec<CameraMode>), String> {
            let lib = lib()?;
            let list = sources()?;
            let activate = list
                .iter()
                .find(|a| {
                    id.is_empty()
                        || string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK) == id
                })
                .ok_or("no such camera")?;
            // SAFETY: a live activation object.
            let source: IMFMediaSource =
                unsafe { activate.ActivateObject() }.map_err(|e| hr("camera activation", &e))?;
            let attrs = attributes(lib, 1)?;
            // SAFETY: a live attribute store; plain setter.
            unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1) }
                .map_err(|e| hr("SetUINT32", &e))?;
            let mut reader = None;
            // SAFETY: resolved function; live source and attributes
            // (borrowed for the call); a valid out pointer.
            let r = unsafe { (lib.create_reader)(source.as_raw(), attrs.as_raw(), &mut reader) };
            if let Err(e) = r.ok() {
                // SAFETY: a live media source.
                let _ = unsafe { source.Shutdown() };
                return Err(hr("MFCreateSourceReaderFromMediaSource", &e));
            }
            let reader = reader.ok_or("no source reader")?;
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mut natives = Vec::new();
            for i in 0..256 {
                // SAFETY: a live reader; the error ends the list.
                let Ok(t) = (unsafe { reader.GetNativeMediaType(stream, i) }) else {
                    break;
                };
                if let Some(m) = mode_of(&t) {
                    natives.push((m, t));
                }
            }
            let mut modes: Vec<CameraMode> = natives.iter().map(|(m, _)| *m).collect();
            modes.sort_by_key(|m| (m.width, m.height, m.fps));
            modes.dedup();
            let open = |source: &IMFMediaSource, e: String| {
                // SAFETY: a live media source.
                let _ = unsafe { source.Shutdown() };
                e
            };
            let mode = choose(&modes).ok_or_else(|| open(&source, "no capture mode".into()))?;
            if let Some((_, t)) = natives.iter().find(|(m, _)| *m == mode) {
                // SAFETY: a live reader and a type it offered.
                unsafe { reader.SetCurrentMediaType(stream, None, t) }
                    .map_err(|e| open(&source, hr("native type", &e)))?;
            }
            let lib_mf = crate::mf::platform().map_err(|e| e.to_string())?;
            let out = lib_mf
                .media_type()
                .map_err(|e| open(&source, hr("media type", &e)))?;
            // SAFETY: a fresh media type, plain setters; a live reader.
            unsafe {
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .and_then(|()| out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
                    .and_then(|()| {
                        out.SetUINT64(
                            &MF_MT_FRAME_SIZE,
                            (u64::from(mode.width) << 32) | u64::from(mode.height),
                        )
                    })
                    .and_then(|()| reader.SetCurrentMediaType(stream, None, &out))
            }
            .map_err(|e| open(&source, hr("NV12 output", &e)))?;
            Ok((
                Reader {
                    reader,
                    source,
                    pitch: mode.width as usize,
                },
                mode,
                modes,
            ))
        }

        pub(crate) fn read(&mut self, mode: CameraMode) -> Result<Option<CameraFrame>, String> {
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mut flags = 0u32;
            let mut time = 0i64;
            let mut sample: Option<IMFSample> = None;
            // SAFETY: a live reader; valid out pointers (synchronous mode:
            // the call blocks until a sample or an event).
            unsafe {
                self.reader.ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            }
            .map_err(|e| hr("ReadSample", &e))?;
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)
                != 0
            {
                return Err("the camera stopped".into());
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            // SAFETY: a live sample from the reader.
            let buffer =
                unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| hr("buffer", &e))?;
            let (bytes, pitch) = if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                // SAFETY: a live 2D buffer; valid out pointers; unlocked
                // below.
                unsafe { b2.Lock2D(&mut scan0, &mut pitch) }.map_err(|e| hr("Lock2D", &e))?;
                // SAFETY: a live, locked 2D buffer.
                let len = unsafe { b2.GetContiguousLength() };
                let r = match (len, usize::try_from(pitch)) {
                    (Ok(len), Ok(p)) if !scan0.is_null() && p > 0 => {
                        // SAFETY: a locked top-down buffer of `len` bytes.
                        Some((
                            unsafe { std::slice::from_raw_parts(scan0, len as usize) }.to_vec(),
                            p,
                        ))
                    }
                    _ => None,
                };
                // SAFETY: balances the Lock2D.
                let _ = unsafe { b2.Unlock2D() };
                r.ok_or("bad camera buffer")?
            } else {
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                // SAFETY: a live buffer; valid out pointers; unlocked below.
                unsafe { buffer.Lock(&mut p, None, Some(&mut len)) }.map_err(|e| hr("Lock", &e))?;
                let v = if p.is_null() {
                    Vec::new()
                } else {
                    // SAFETY: the locked buffer holds `len` valid bytes.
                    unsafe { std::slice::from_raw_parts(p, len as usize) }.to_vec()
                };
                // SAFETY: balances the Lock.
                let _ = unsafe { buffer.Unlock() };
                (v, self.pitch)
            };
            let data = nv12_to_i420(&bytes, mode.width, mode.height, pitch)
                .ok_or("camera buffer too small")?;
            Ok(Some(CameraFrame {
                data,
                width: mode.width,
                height: mode.height,
                time_us: time / 10,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_is_repacked() {
        // 4x2: Y rows then one UV row, pitch 6.
        let src = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0, 10, 20, 11, 21, 0, 0];
        let out = nv12_to_i420(&src, 4, 2, 6).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21]);
        assert!(nv12_to_i420(&src[..10], 4, 2, 6).is_none());
        assert!(nv12_to_i420(&src, 3, 2, 6).is_none());
    }
}
