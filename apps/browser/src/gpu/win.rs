//! Windows presentation for the GPU process (docs/design-gpu-process.md
//! §4): the GPU process owns a child window per browser window, created
//! under a hidden owner window of its own on a thread that only pumps
//! messages; the browser re-parents it into its top-level window
//! (`SetParent`) and keeps it sized to the client area. The GPU process
//! never touches a browser window (its job forbids foreign USER handles),
//! and the child is disabled, so mouse input goes to the browser window
//! and `WindowFromPoint` skips it.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::num::NonZeroIsize;
use std::ptr;
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ValidateRect;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE, GetMessageW,
    GetWindowLongPtrW, GetWindowThreadProcessId, HTTRANSPARENT, IsWindow, MA_NOACTIVATE, MSG,
    PostMessageW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    WM_APP, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_NOPARENTNOTIFY,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

/// How long the GPU process's render thread waits for its window thread.
const WINDOW_WAIT: Duration = Duration::from_secs(10);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hwnd(v: isize) -> HWND {
    v as HWND
}

// ---------------------------------------------------------------------------
// GPU process side
// ---------------------------------------------------------------------------

#[link(name = "dwmapi", kind = "raw-dylib")]
unsafe extern "system" {
    /// Blocks until the desktop compositor's next composition pass (one
    /// per display refresh).
    fn DwmFlush() -> i32;
}

/// Waits for the desktop compositor's next frame (`false`: it cannot
/// tell, e.g. no compositor; the caller sleeps instead).
pub(crate) fn wait_for_compositor() -> bool {
    // SAFETY: DwmFlush takes no arguments and only blocks the caller.
    unsafe { DwmFlush() >= 0 }
}

enum Request {
    Create(u32, u32, mpsc::Sender<io::Result<isize>>),
    Destroy(isize),
}

/// Requests for the window thread (there is one per GPU process).
static REQUESTS: Mutex<VecDeque<Request>> = Mutex::new(VecDeque::new());

/// The GPU process's window thread: creates and destroys its child
/// windows and pumps their messages, so the browser's thread (whose input
/// queue a cross-process child window is attached to) never waits on a
/// busy GPU thread.
#[derive(Debug)]
pub(crate) struct WindowThread {
    owner: isize,
}

impl WindowThread {
    /// Starts the thread and its hidden owner window.
    pub(crate) fn start() -> io::Result<WindowThread> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("rustomium-gpu-windows".into())
            .spawn(move || pump(&tx))?;
        let owner = rx
            .recv_timeout(WINDOW_WAIT)
            .map_err(|_| io::Error::other("the window thread did not start"))??;
        Ok(WindowThread { owner })
    }

    fn post(&self, request: Request) -> io::Result<()> {
        REQUESTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(request);
        // SAFETY: plain message post to our own window (a stale handle
        // only makes the call fail).
        if unsafe { PostMessageW(hwnd(self.owner), WM_APP, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A new child window (hidden, `width` × `height` device pixels).
    pub(crate) fn create(&self, width: u32, height: u32) -> io::Result<ChildWindow> {
        let (tx, rx) = mpsc::channel();
        self.post(Request::Create(width, height, tx))?;
        let window = rx
            .recv_timeout(WINDOW_WAIT)
            .map_err(|_| io::Error::other("the window thread did not answer"))??;
        Ok(ChildWindow(window))
    }

    /// Destroys `window` (on its thread).
    pub(crate) fn destroy(&self, window: ChildWindow) {
        let _ = self.post(Request::Destroy(window.0));
    }
}

const CLASS: &str = "rustomium-gpu-surface";

fn pump(ready: &mpsc::Sender<io::Result<isize>>) {
    let class = wide(CLASS);
    // SAFETY: null asks for this executable's module handle.
    let instance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        // SAFETY: zero is a valid value for the remaining fields (no icon,
        // cursor, brush or menu).
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `wc` is fully initialized; `class` outlives the call.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        let _ = ready.send(Err(io::Error::last_os_error()));
        return;
    }
    // SAFETY: registered class, NUL-terminated strings, no parent.
    let owner = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            ptr::null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        )
    };
    if owner.is_null() {
        let _ = ready.send(Err(io::Error::last_os_error()));
        return;
    }
    let _ = ready.send(Ok(owner as isize));
    // SAFETY: zero is a valid MSG.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `msg` is a valid out-pointer; all windows of this thread.
        let r = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        if msg.message == WM_APP && msg.hwnd == owner {
            let requests: Vec<Request> = REQUESTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
                .collect();
            for request in requests {
                match request {
                    Request::Create(w, h, reply) => {
                        let w = i32::try_from(w.max(1)).unwrap_or(i32::MAX);
                        let h = i32::try_from(h.max(1)).unwrap_or(i32::MAX);
                        // SAFETY: registered class; `owner` is our window
                        // on this thread; the child is created hidden.
                        let child = unsafe {
                            CreateWindowExW(
                                WS_EX_NOPARENTNOTIFY,
                                class.as_ptr(),
                                ptr::null(),
                                WS_CHILD | WS_DISABLED | WS_CLIPSIBLINGS,
                                0,
                                0,
                                w,
                                h,
                                owner,
                                ptr::null_mut(),
                                instance,
                                ptr::null(),
                            )
                        };
                        let _ = reply.send(if child.is_null() {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(child as isize)
                        });
                    }
                    Request::Destroy(w) => {
                        // SAFETY: our own window (or a stale handle, which
                        // makes the call fail).
                        unsafe { DestroyWindow(hwnd(w)) };
                    }
                }
            }
            continue;
        }
        // SAFETY: `msg` was filled by GetMessageW.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The child windows' procedure: transparent to hit testing, never
/// activated, painted only by the swap chain.
unsafe extern "system" fn window_proc(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            // SAFETY: `window` is the window being painted.
            unsafe { ValidateRect(window, ptr::null()) };
            0
        }
        // SAFETY: the arguments are the ones the system passed.
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}

/// A child window of the GPU process, as a presentation target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildWindow(isize);

impl ChildWindow {
    /// The `HWND` value (sent to the browser).
    pub(crate) fn id(self) -> u64 {
        self.0 as u64
    }

    /// Whether the window still exists (the browser may have closed its
    /// window, and with it ours).
    pub(crate) fn exists(self) -> bool {
        // SAFETY: IsWindow accepts any value.
        unsafe { IsWindow(hwnd(self.0)) != 0 }
    }
}

impl HasWindowHandle for ChildWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let h = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(h));
        // SAFETY: the window lives until `WindowThread::destroy`, which
        // the GPU process calls only after dropping the surface that
        // borrows it.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for ChildWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::windows())
    }
}

// ---------------------------------------------------------------------------
// Browser side
// ---------------------------------------------------------------------------

/// The `HWND` of a browser window.
pub(crate) fn window_of(window: &winit::window::Window) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Makes `child` (a window of process `pid`) a child of the browser
/// window `parent`, covering its client area (`width` × `height` device
/// pixels), and shows it.
pub(crate) fn adopt(
    child: u64,
    pid: u32,
    parent: isize,
    width: u32,
    height: u32,
) -> io::Result<()> {
    let child = hwnd(child as isize);
    let mut owner = 0u32;
    // SAFETY: both calls accept any window value; `owner` is a valid local.
    let alive = unsafe { IsWindow(child) != 0 && GetWindowThreadProcessId(child, &mut owner) != 0 };
    if !alive || owner != pid {
        return Err(io::Error::other("not a window of the GPU process"));
    }
    // The browser window never paints over the child (it has no
    // surface of its own while the GPU process presents).
    // SAFETY: `parent` is our window; reading and setting its style.
    unsafe {
        let style = GetWindowLongPtrW(hwnd(parent), GWL_STYLE);
        SetWindowLongPtrW(hwnd(parent), GWL_STYLE, style | WS_CLIPCHILDREN as isize);
    }
    // SAFETY: `child` is a window of the GPU process, `parent` ours.
    if unsafe { SetParent(child, hwnd(parent)) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    let ok = unsafe {
        SetWindowPos(
            child,
            ptr::null_mut(),
            0,
            0,
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Resizes an adopted child window (device pixels).
pub(crate) fn resize(child: u64, width: u32, height: u32) {
    // SAFETY: any window value is accepted; a stale one fails.
    unsafe {
        SetWindowPos(
            hwnd(child as isize),
            ptr::null_mut(),
            0,
            0,
            i32::try_from(width.max(1)).unwrap_or(i32::MAX),
            i32::try_from(height.max(1)).unwrap_or(i32::MAX),
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER,
        );
    }
}

/// Hides an adopted child window and gives it back to the desktop, so it
/// outlives the browser window it was in until the GPU process destroys
/// it (it may be presenting into it right now).
pub(crate) fn release(child: u64) {
    let child = hwnd(child as isize);
    // SAFETY: any window value is accepted; a stale one fails.
    unsafe {
        ShowWindow(child, SW_HIDE);
        SetParent(child, ptr::null_mut());
    }
}
