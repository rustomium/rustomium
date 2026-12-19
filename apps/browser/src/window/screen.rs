//! The screen a browser window is on and the window's outer rectangle, for
//! `window.screen`, `outerWidth`/`outerHeight` and `screenX`/`screenY`
//! (sent to every renderer of the window's tabs, see `Tab::set_screen`).
//!
//! Values are in CSS px of the monitor's scale factor, as Chrome reports
//! them (device-independent pixels): physical desktop coordinates divided
//! by the scale.

use rustomium_renderer::ScreenInfo;
use winit::window::Window;

/// The screen and outer rectangle of `window` (`None`: no monitor known).
pub(super) fn screen_info(window: &Window) -> Option<ScreenInfo> {
    let monitor = window.current_monitor()?;
    let scale = monitor.scale_factor();
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let pos = monitor.position();
    let size = monitor.size();
    let screen = (
        f64::from(pos.x),
        f64::from(pos.y),
        f64::from(size.width),
        f64::from(size.height),
    );
    let avail = work_area(&monitor).unwrap_or(screen);
    let outer = window.outer_position().ok();
    let outer_size = window.outer_size();
    let (wx, wy) = outer.map_or((screen.0, screen.1), |p| (f64::from(p.x), f64::from(p.y)));
    let css = |v: f64| (v / scale) as f32;
    Some(ScreenInfo {
        x: css(screen.0),
        y: css(screen.1),
        width: css(screen.2),
        height: css(screen.3),
        avail_x: css(avail.0),
        avail_y: css(avail.1),
        avail_width: css(avail.2),
        avail_height: css(avail.3),
        color_depth: 24,
        window_x: css(wx),
        window_y: css(wy),
        window_width: css(f64::from(outer_size.width)),
        window_height: css(f64::from(outer_size.height)),
        max_touch_points: super::touch::max_touch_points(),
    })
}

/// The monitor's work area (without the taskbar), physical px.
#[cfg(windows)]
#[allow(unsafe_code)]
fn work_area(monitor: &winit::monitor::MonitorHandle) -> Option<(f64, f64, f64, f64)> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    use winit::platform::windows::MonitorHandleExtWindows;
    let handle = monitor.hmonitor() as HMONITOR;
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    // SAFETY: `handle` is a monitor handle winit got from the system, and
    // `info` is a MONITORINFO with its size set, as the call requires.
    if unsafe { GetMonitorInfoW(handle, &mut info) } == 0 {
        return None;
    }
    let r = info.rcWork;
    Some((
        f64::from(r.left),
        f64::from(r.top),
        f64::from(r.right - r.left),
        f64::from(r.bottom - r.top),
    ))
}

/// The monitor's work area: the system does not tell, the whole screen.
#[cfg(not(windows))]
fn work_area(_monitor: &winit::monitor::MonitorHandle) -> Option<(f64, f64, f64, f64)> {
    None
}
