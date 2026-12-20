//! Screen capture on Windows: the screens and application windows the
//! picker offers (Win32 enumeration) and their capture through
//! Windows.Graphics.Capture (Windows 10 1903 and later): a free-threaded
//! frame pool on a Direct3D 11 device, each new frame copied to a staging
//! texture and read back as BGRA. Windows draws its yellow capture border
//! around the captured surface for as long as the capture runs.
//!
//! Everything here runs on the capture's own thread (the COM objects are
//! created and used there), except [`surfaces`].

#![allow(unsafe_code)]

use std::ffi::c_void;

use rustomium_media::capture::display::{Bgra, DisplaySurface};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};

use super::{Grab, Surface};

/// Most windows listed.
const MAX_WINDOWS: usize = 64;

/// The effective DPI of `monitor`: `GetDpiForMonitor` from `shcore.dll`,
/// loaded at run time (importing it names the API set
/// `api-ms-win-shcore-scaling-l1-1-1.dll`, which the packaging's import
/// check does not allow).
fn monitor_dpi(monitor: HMONITOR) -> Option<u32> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, i32, *mut u32, *mut u32) -> i32;
    let name: Vec<u16> = "shcore.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated wide string; System32 only. The module
    // stays loaded (a system DLL the process uses anyway).
    let module = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return None;
    }
    // SAFETY: a valid module handle and a NUL-terminated ANSI name.
    let f = unsafe { GetProcAddress(module, c"GetDpiForMonitor".as_ptr().cast()) }?;
    // SAFETY: `GetDpiForMonitor`'s documented signature.
    let f: GetDpiForMonitorFn = unsafe { std::mem::transmute(f) };
    let (mut x, mut y) = (0u32, 0u32);
    // SAFETY: a monitor handle from `EnumDisplayMonitors`; out pointers to
    // locals. 0 is MDT_EFFECTIVE_DPI.
    let hr = unsafe { f(monitor, 0, &mut x, &mut y) };
    (hr >= 0 && x > 0).then_some(x)
}

unsafe extern "system" fn monitor_proc(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> windows_sys::core::BOOL {
    // SAFETY: `data` is the `&mut Vec<Surface>` `surfaces` passed, alive
    // for the whole enumeration.
    let out = unsafe { &mut *(data as *mut Vec<Surface>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` is a MONITORINFOEXW with its size set.
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) } == 0 {
        return 1;
    }
    let r = info.monitorInfo.rcMonitor;
    let size = (
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    );
    let primary = info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
    let n = out
        .iter()
        .filter(|s| s.surface == DisplaySurface::Monitor)
        .count()
        + 1;
    let label = if primary {
        format!("Entire screen {n} (main, {}×{})", size.0, size.1)
    } else {
        format!("Entire screen {n} ({}×{})", size.0, size.1)
    };
    out.push(Surface {
        surface: DisplaySurface::Monitor,
        handle: monitor as usize,
        label,
        size,
        pixel_ratio: monitor_dpi(monitor).map_or(1.0, |d| f64::from(d) / 96.0),
        own: false,
        primary,
    });
    1
}

fn window_title(hwnd: HWND) -> String {
    // SAFETY: any window handle (stale ones return 0).
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: `buf` has room for `len` characters and the NUL.
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Whether `hwnd` is a window the user would recognize as one: visible,
/// not minimized, not cloaked (other virtual desktops, suspended UWP
/// apps), unowned, not a tool window, with a title.
fn listed(hwnd: HWND) -> bool {
    // SAFETY: window handles from `EnumWindows`; out pointers to locals of
    // the attribute's size.
    unsafe {
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 || !GetWindow(hwnd, GW_OWNER).is_null()
        {
            return false;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
        hr < 0 || cloaked == 0
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
    // SAFETY: `data` is the `&mut Vec<Surface>` `surfaces` passed.
    let out = unsafe { &mut *(data as *mut Vec<Surface>) };
    if out.len() >= MAX_WINDOWS || !listed(hwnd) {
        return 1;
    }
    let title = window_title(hwnd);
    if title.trim().is_empty() {
        return 1;
    }
    let mut r = RECT::default();
    // SAFETY: a window handle; `r` is a RECT, the attribute's type.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&raw mut r).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if hr < 0 || r.right <= r.left || r.bottom <= r.top {
        return 1;
    }
    let mut pid = 0u32;
    // SAFETY: a window handle and an out pointer to a local.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    out.push(Surface {
        surface: DisplaySurface::Window,
        handle: hwnd as usize,
        label: title.chars().take(200).collect(),
        size: ((r.right - r.left) as u32, (r.bottom - r.top) as u32),
        pixel_ratio: 1.0,
        own: pid == std::process::id(),
        primary: false,
    });
    1
}

/// The screens (the main one first) and the application windows, in
/// z-order.
pub(super) fn surfaces() -> Vec<Surface> {
    let mut out: Vec<Surface> = Vec::new();
    // SAFETY: the callback only runs during the call; `out` outlives it.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(monitor_proc),
            (&raw mut out) as LPARAM,
        );
    }
    out.sort_by_key(|s| !s.primary);
    let mut windows: Vec<Surface> = Vec::new();
    // SAFETY: as above.
    unsafe {
        EnumWindows(Some(window_proc), (&raw mut windows) as LPARAM);
    }
    out.extend(windows);
    out
}

/// Whether the window `handle` still exists.
fn window_alive(handle: usize) -> bool {
    // SAFETY: any value is accepted (an invalid handle returns false).
    unsafe { IsWindow(handle as HWND) != 0 }
}

/// A Windows.Graphics.Capture session of one surface.
pub(super) struct Grabber {
    surface: DisplaySurface,
    handle: usize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pixels: Vec<u8>,
}

/// Initializes the Windows Runtime on the capture's thread (it stays
/// initialized until the thread ends) and pins `GraphicsCapture.dll`:
/// its thread-pool callbacks may still run after the last capture object
/// is released, and COM would otherwise unload it under them when the
/// apartment ends (seen as crashes in `<Unloaded_GraphicsCapture.dll>`).
fn init_runtime() {
    // SAFETY: initializes the Windows Runtime (multithreaded) on this
    // thread; an apartment already set is harmless (an error we ignore).
    let _ = unsafe {
        windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        )
    };
}

/// Pins `GraphicsCapture.dll` (once it is loaded) for the process's life.
fn pin_capture_dll() {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    let name: Vec<u16> = "GraphicsCapture.dll".encode_utf16().chain([0]).collect();
    let mut module = std::ptr::null_mut();
    // SAFETY: a NUL-terminated wide string and an out pointer to a local;
    // pinning only adds a reference that is never released.
    unsafe { GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_PIN, name.as_ptr(), &mut module) };
}

fn err(e: windows::core::Error) -> String {
    e.message().to_string()
}

impl Grabber {
    /// Starts capturing `surface` (with the mouse pointer when `cursor`).
    pub(super) fn open(s: &Surface, cursor: bool) -> Result<Grabber, String> {
        init_runtime();
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("Windows.Graphics.Capture is not supported".into());
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(err)?;
        pin_capture_dll();
        // SAFETY: a monitor or window handle from `surfaces` (a stale one
        // makes the call fail).
        let item: GraphicsCaptureItem = unsafe {
            match s.surface {
                DisplaySurface::Monitor => interop.CreateForMonitor(
                    windows::Win32::Graphics::Gdi::HMONITOR(s.handle as *mut c_void),
                ),
                _ => interop
                    .CreateForWindow(windows::Win32::Foundation::HWND(s.handle as *mut c_void)),
            }
        }
        .map_err(err)?;
        let mut device = None;
        let mut context = None;
        // SAFETY: out pointers to locals; no adapter (the default one).
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(err)?;
        let (device, context) = device.zip(context).ok_or("no Direct3D 11 device")?;
        // The free-threaded frame pool uses the device from the system's
        // threads too: its immediate context must be serialized.
        let mt: ID3D11Multithread = context.cast().map_err(err)?;
        // SAFETY: a valid interface of the context just created.
        let _ = unsafe { mt.SetMultithreadProtected(true) };
        let dxgi: IDXGIDevice = device.cast().map_err(err)?;
        // SAFETY: a valid DXGI device.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.map_err(err)?;
        let winrt_device: IDirect3DDevice = inspectable.cast().map_err(err)?;
        let pool_size = item.Size().map_err(err)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            pool_size,
        )
        .map_err(err)?;
        let session = pool.CreateCaptureSession(&item).map_err(err)?;
        // Windows 10 2004 and later; older ones always show the pointer.
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        session.StartCapture().map_err(err)?;
        Ok(Grabber {
            surface: s.surface,
            handle: s.handle,
            device,
            context,
            winrt_device,
            pool,
            session,
            pool_size,
            staging: None,
            pixels: Vec::new(),
        })
    }

    /// Hands the newest frame (if one arrived since the last call) to
    /// `take`.
    pub(super) fn grab(&mut self, take: &mut dyn FnMut(Bgra<'_>)) -> Grab {
        if self.surface == DisplaySurface::Window && !window_alive(self.handle) {
            return Grab::Gone;
        }
        // Drain to the newest frame.
        let mut newest = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            newest = Some(f);
        }
        let Some(frame) = newest else {
            return Grab::Same;
        };
        let read = (|| -> windows::core::Result<bool> {
            let content = frame.ContentSize()?;
            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            // SAFETY: the frame's surface is a Direct3D 11 texture.
            let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `desc` is a valid out pointer.
            unsafe { texture.GetDesc(&mut desc) };
            let staging = match &self.staging {
                Some((t, w, h)) if *w == desc.Width && *h == desc.Height => t.clone(),
                _ => {
                    let sd = D3D11_TEXTURE2D_DESC {
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                        MipLevels: 1,
                        ArraySize: 1,
                        ..desc
                    };
                    let mut t = None;
                    // SAFETY: a valid description; out pointer to a local.
                    unsafe { self.device.CreateTexture2D(&sd, None, Some(&mut t))? };
                    let t = t.ok_or_else(windows::core::Error::empty)?;
                    self.staging = Some((t.clone(), desc.Width, desc.Height));
                    t
                }
            };
            // SAFETY: both textures belong to `self.device`, with equal
            // sizes and formats.
            unsafe { self.context.CopyResource(&staging, &texture) };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: a staging texture with CPU read access.
            unsafe {
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            }
            let w = (content.Width.max(1) as u32).min(desc.Width);
            let h = (content.Height.max(1) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let len = pitch * (h as usize - 1) + w as usize * 4;
            self.pixels.clear();
            // SAFETY: the mapping holds `desc.Height` rows of `pitch`
            // bytes; `h <= desc.Height` and `w * 4 <= pitch`. Copied
            // before `Unmap`.
            self.pixels.extend_from_slice(unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len)
            });
            // SAFETY: mapped above.
            unsafe { self.context.Unmap(&staging, 0) };
            take(Bgra {
                data: &self.pixels,
                width: w,
                height: h,
                stride: pitch,
            });
            // The surface changed size: frames of the new size from now on.
            if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height {
                self.pool_size = content;
                self.pool.Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content,
                )?;
            }
            Ok(true)
        })();
        match read {
            Ok(_) => Grab::New,
            Err(e) => {
                eprintln!("rustomium: screen capture: {}", e.message());
                Grab::Same
            }
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The main screen is listed and, where Windows.Graphics.Capture
    /// works (an interactive desktop), its pictures arrive.
    #[test]
    fn grabs_the_main_screen() {
        let all = surfaces();
        let Some(screen) = all.iter().find(|s| s.surface == DisplaySurface::Monitor) else {
            eprintln!("no screen (a service session?)");
            return;
        };
        assert!(screen.size.0 > 0 && screen.size.1 > 0);
        assert!(screen.pixel_ratio >= 1.0);
        let mut g = match Grabber::open(screen, false) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("screen capture unavailable here: {e}");
                return;
            }
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got = None;
        while got.is_none() && std::time::Instant::now() < deadline {
            if let Grab::New = g.grab(&mut |b: Bgra<'_>| {
                got = Some((b.width, b.height, b.stride, b.data.len()));
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (w, h, stride, len) = got.expect("no picture within 5 s");
        assert!(w > 0 && h > 0 && stride >= w as usize * 4);
        assert!(len >= stride * (h as usize - 1) + w as usize * 4);
    }
}
