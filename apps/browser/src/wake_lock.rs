//! Screen Wake Lock in the OS (<https://w3c.github.io/screen-wake-lock/>):
//! while any tab holds a screen lock (its renderer says so, see
//! `PageRequest::WakeLock`), the display stays on and the system does not
//! go to sleep for idleness. Windows: a power request
//! (`PowerRequestDisplayRequired`, listed by `powercfg /requests`); Linux:
//! `org.freedesktop.ScreenSaver.Inhibit` on the session bus; macOS: an
//! IOKit power assertion (`PreventUserIdleDisplaySleep`).

use std::cell::RefCell;
use std::collections::HashSet;

/// Why the display stays on (shown by the OS's power tools).
const REASON: &str = "A web page is keeping the screen on (Screen Wake Lock)";

#[derive(Default)]
struct State {
    tabs: HashSet<u64>,
    held: Option<os::Held>,
}

thread_local! {
    // The UI thread's (Windows power requests belong to their creator).
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Tab `tab` holds a screen lock (`hold`) or no longer does (also when it
/// closes or navigates).
pub(crate) fn set(tab: u64, hold: bool) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let changed = if hold {
            st.tabs.insert(tab)
        } else {
            st.tabs.remove(&tab)
        };
        if !changed {
            return;
        }
        if st.tabs.is_empty() {
            // Dropping releases the OS request.
            st.held = None;
        } else if st.held.is_none() {
            st.held = os::Held::acquire();
        }
    });
}

#[cfg(windows)]
mod os {
    #![allow(unsafe_code)]

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    };
    use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    pub(super) struct Held(HANDLE);

    impl Held {
        pub(super) fn acquire() -> Option<Held> {
            let mut reason: Vec<u16> = super::REASON.encode_utf16().chain([0]).collect();
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: reason.as_mut_ptr(),
                },
            };
            // SAFETY: `context` is a valid simple-string REASON_CONTEXT whose
            // NUL-terminated string outlives the call (the OS copies it).
            let h = unsafe { PowerCreateRequest(&context) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return None;
            }
            // SAFETY: `h` is the power request handle just created.
            if unsafe { PowerSetRequest(h, PowerRequestDisplayRequired) } == 0 {
                // SAFETY: `h` is ours and closed once.
                unsafe { CloseHandle(h) };
                return None;
            }
            Some(Held(h))
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the request set in `acquire`, cleared and
            // closed exactly once here.
            unsafe {
                PowerClearRequest(self.0, PowerRequestDisplayRequired);
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use zbus::blocking::Connection;

    const SERVICE: &str = "org.freedesktop.ScreenSaver";
    const PATH: &str = "/org/freedesktop/ScreenSaver";

    /// The inhibition: released by `UnInhibit` or when the connection
    /// closes.
    pub(super) struct Held {
        conn: Connection,
        cookie: u32,
    }

    impl Held {
        pub(super) fn acquire() -> Option<Held> {
            let conn = Connection::session().ok()?;
            let reply = conn
                .call_method(
                    Some(SERVICE),
                    PATH,
                    Some(SERVICE),
                    "Inhibit",
                    &("rustOmium", super::REASON),
                )
                .ok()?;
            let cookie: u32 = reply.body().deserialize().ok()?;
            Some(Held { conn, cookie })
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.conn.call_method(
                Some(SERVICE),
                PATH,
                Some(SERVICE),
                "UnInhibit",
                &(self.cookie,),
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    #![allow(unsafe_code)]

    use objc2_core_foundation::CFString;

    type IOPMAssertionID = u32;
    type IOReturn = i32;
    /// `kIOPMAssertionLevelOn`.
    const LEVEL_ON: u32 = 255;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            kind: &CFString,
            level: u32,
            name: &CFString,
            id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(id: IOPMAssertionID) -> IOReturn;
    }

    pub(super) struct Held(IOPMAssertionID);

    impl Held {
        pub(super) fn acquire() -> Option<Held> {
            let kind = CFString::from_str("PreventUserIdleDisplaySleep");
            let name = CFString::from_str(super::REASON);
            let mut id: IOPMAssertionID = 0;
            // SAFETY: both strings are live CFStrings and `id` is a valid
            // out pointer for the call.
            let r = unsafe { IOPMAssertionCreateWithName(&kind, LEVEL_ON, &name, &mut id) };
            (r == 0).then_some(Held(id))
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the assertion created in `acquire`,
            // released exactly once here.
            unsafe { IOPMAssertionRelease(self.0) };
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod os {
    pub(super) struct Held;

    impl Held {
        pub(super) fn acquire() -> Option<Held> {
            None
        }
    }
}
