//! Touch input: the touch contacts the system supports
//! (`navigator.maxTouchPoints`, and whether pages get the `ontouch*`
//! handlers), and the mouse messages Windows makes up from touch and pen
//! input, which the browser ignores (it gets the contacts themselves as
//! winit `Touch` events).

use std::sync::atomic::{AtomicU8, Ordering};

/// Contacts reported after the first touch where the system does not tell.
const ASSUMED_TOUCH_POINTS: u8 = 10;

/// A touch was seen (systems that do not report touch support).
static TOUCH_SEEN: AtomicU8 = AtomicU8::new(0);

/// Notes that a touch contact arrived: systems that do not report their
/// touch support count as touch-capable from then on.
pub(super) fn touch_seen() {
    TOUCH_SEEN.store(ASSUMED_TOUCH_POINTS, Ordering::Relaxed);
}

/// The touch contacts the system supports (0: no touch input).
pub(super) fn max_touch_points() -> u8 {
    system_touch_points().max(TOUCH_SEEN.load(Ordering::Relaxed))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn system_touch_points() -> u8 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_MAXIMUMTOUCHES};
    // SAFETY: GetSystemMetrics takes no pointers and has no preconditions.
    let n = unsafe { GetSystemMetrics(SM_MAXIMUMTOUCHES) };
    u8::try_from(n.clamp(0, 32)).unwrap_or(0)
}

#[cfg(not(windows))]
fn system_touch_points() -> u8 {
    0
}

/// Whether the mouse message being handled was made up by Windows from a
/// touch or pen contact (the `MI_WP_SIGNATURE` in its extra information).
/// winit hands its events over while the message is processed, so the
/// extra information of the current message is the event's.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(super) fn promoted_mouse() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo;
    const MI_WP_SIGNATURE: isize = 0xFF51_5700;
    const SIGNATURE_MASK: isize = 0xFFFF_FF00;
    // SAFETY: GetMessageExtraInfo takes no arguments and only reads the
    // calling thread's message state.
    let info = unsafe { GetMessageExtraInfo() };
    info & SIGNATURE_MASK == MI_WP_SIGNATURE
}

/// Other systems do not make up mouse input from touches.
#[cfg(not(windows))]
pub(super) fn promoted_mouse() -> bool {
    false
}
