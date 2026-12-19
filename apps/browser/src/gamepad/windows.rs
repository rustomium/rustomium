//! Gamepads on Windows: XInput (Xbox and XInput-compatible pads, in the
//! standard mapping, with their two rumble motors) and
//! Windows.Gaming.Input's raw game controllers for the pads XInput does
//! not see (in their own button and axis order; each hat becomes four
//! buttons after them). XInput is loaded at run time (`xinput1_4.dll`, else
//! `xinput9_1_0.dll`) so the executable imports nothing new.

#![allow(unsafe_code)]

use windows::Gaming::Input::{GameControllerSwitchPosition, Gamepad, RawGameController};

use super::{Backend, RawPad, analog, digital};

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct XInputGamepad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    thumb_lx: i16,
    thumb_ly: i16,
    thumb_rx: i16,
    thumb_ry: i16,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct XInputState {
    packet: u32,
    gamepad: XInputGamepad,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct XInputVibration {
    left: u16,
    right: u16,
}

type GetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
type SetStateFn = unsafe extern "system" fn(u32, *mut XInputVibration) -> u32;

/// `XINPUT_GAMEPAD_TRIGGER_THRESHOLD`.
const TRIGGER_THRESHOLD: f64 = 30.0 / 255.0;

struct XInput {
    get: GetStateFn,
    set: Option<SetStateFn>,
}

impl XInput {
    fn load() -> Option<XInput> {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        for dll in ["xinput1_4.dll", "xinput9_1_0.dll"] {
            let name: Vec<u16> = dll.encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated wide string; System32 only. The
            // module stays loaded for the life of the process.
            let module = unsafe {
                LoadLibraryExW(
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                continue;
            }
            // `XInputGetStateEx` (ordinal 100) also reports the guide
            // button; `XInputGetState` otherwise.
            // SAFETY: `module` is loaded; an ordinal is passed as the low
            // word of the name pointer (MAKEINTRESOURCEA).
            let ex = unsafe { GetProcAddress(module, 100usize as *const u8) };
            // SAFETY: as above, with a NUL-terminated name.
            let plain = unsafe { GetProcAddress(module, c"XInputGetState".as_ptr().cast()) };
            // SAFETY: as above.
            let set = unsafe { GetProcAddress(module, c"XInputSetState".as_ptr().cast()) };
            let Some(get) = ex.or(plain) else { continue };
            // SAFETY: both exports have these signatures (XInput.h); the
            // ordinal export takes the same arguments as XInputGetState.
            let get: GetStateFn = unsafe { std::mem::transmute(get) };
            // SAFETY: as above.
            let set: Option<SetStateFn> = set.map(|f| unsafe { std::mem::transmute(f) });
            return Some(XInput { get, set });
        }
        None
    }

    fn state(&self, user: u32) -> Option<XInputState> {
        let mut s = XInputState::default();
        // SAFETY: `s` is a valid XINPUT_STATE for the call to fill.
        (unsafe { (self.get)(user, &mut s) } == 0).then_some(s)
    }

    fn rumble(&self, user: u32, strong: f64, weak: f64) {
        let Some(set) = self.set else { return };
        let mut v = XInputVibration {
            left: (strong.clamp(0.0, 1.0) * 65535.0) as u16,
            right: (weak.clamp(0.0, 1.0) * 65535.0) as u16,
        };
        // SAFETY: `v` is a valid XINPUT_VIBRATION for the call.
        unsafe { set(user, &mut v) };
    }
}

/// The standard mapping of an XInput state.
fn xinput_pad(user: u32, s: &XInputState) -> RawPad {
    let g = s.gamepad;
    let b = |bit: u16| digital(g.buttons & bit != 0);
    let axis = |v: i16| {
        if v < 0 {
            f64::from(v) / 32768.0
        } else {
            f64::from(v) / 32767.0
        }
    };
    RawPad {
        key: format!("xinput:{user}"),
        // Chrome's id for XInput pads.
        id: "Xbox 360 Controller (XInput STANDARD GAMEPAD)".into(),
        standard: true,
        axes: vec![
            axis(g.thumb_lx),
            -axis(g.thumb_ly),
            axis(g.thumb_rx),
            -axis(g.thumb_ry),
        ],
        buttons: vec![
            b(0x1000), // A
            b(0x2000), // B
            b(0x4000), // X
            b(0x8000), // Y
            b(0x0100), // left shoulder
            b(0x0200), // right shoulder
            analog(f64::from(g.left_trigger) / 255.0, TRIGGER_THRESHOLD),
            analog(f64::from(g.right_trigger) / 255.0, TRIGGER_THRESHOLD),
            b(0x0020), // back
            b(0x0010), // start
            b(0x0040), // left stick
            b(0x0080), // right stick
            b(0x0001), // up
            b(0x0002), // down
            b(0x0004), // left
            b(0x0008), // right
            b(0x0400), // guide (XInputGetStateEx only)
        ],
        dual_rumble: true,
        trigger_rumble: false,
    }
}

/// A Windows.Gaming.Input controller XInput does not handle.
struct Raw {
    key: String,
    controller: RawGameController,
    id: String,
    buttons: usize,
    switches: usize,
    axes: usize,
}

pub(super) struct Pads {
    xinput: Option<XInput>,
    connected: [bool; 4],
    raw: Vec<Raw>,
    /// The token of the (empty) `RawGameControllerAdded` handler: with a
    /// handler the OS keeps the controller list current.
    added: Option<i64>,
}

impl Pads {
    pub(super) fn new() -> Pads {
        // Windows.Gaming.Input needs COM on this thread.
        // SAFETY: plain call; the reader thread stays in the MTA.
        unsafe {
            windows_sys::Win32::System::Com::CoInitializeEx(
                std::ptr::null(),
                windows_sys::Win32::System::Com::COINIT_MULTITHREADED as u32,
            );
        }
        let added =
            RawGameController::RawGameControllerAdded(&windows::Foundation::EventHandler::<
                RawGameController,
            >::new(|_, _| Ok(())))
            .ok();
        Pads {
            xinput: XInput::load(),
            connected: [false; 4],
            raw: Vec::new(),
            added,
        }
    }
}

impl Drop for Pads {
    fn drop(&mut self) {
        if let Some(t) = self.added {
            let _ = RawGameController::RemoveRawGameControllerAdded(t);
        }
    }
}

impl Backend for Pads {
    fn rescan(&mut self) {
        if let Some(x) = &self.xinput {
            for user in 0..4u32 {
                self.connected[user as usize] = x.state(user).is_some();
            }
        }
        let Ok(list) = RawGameController::RawGameControllers() else {
            return;
        };
        let mut found = Vec::new();
        for c in list {
            // Pads with an XInput (Xbox) interface are read through XInput.
            if Gamepad::FromGameController(&c).is_ok() {
                continue;
            }
            let Ok(key) = c.NonRoamableId().map(|s| s.to_string()) else {
                continue;
            };
            if let Some(i) = self.raw.iter().position(|r| r.key == key) {
                found.push(self.raw.swap_remove(i));
                continue;
            }
            let count = |r: windows::core::Result<i32>| r.map_or(0, |n| n.clamp(0, 64) as usize);
            let name = c.DisplayName().map(|s| s.to_string()).unwrap_or_default();
            let vendor = c.HardwareVendorId().unwrap_or(0);
            let product = c.HardwareProductId().unwrap_or(0);
            found.push(Raw {
                key,
                id: super::id_for(&name, vendor, product, false),
                buttons: count(c.ButtonCount()),
                switches: count(c.SwitchCount()),
                axes: count(c.AxisCount()),
                controller: c,
            });
        }
        self.raw = found;
    }

    fn poll(&mut self, out: &mut Vec<RawPad>) {
        if let Some(x) = &self.xinput {
            for user in 0..4u32 {
                if !self.connected[user as usize] {
                    continue;
                }
                match x.state(user) {
                    Some(s) => out.push(xinput_pad(user, &s)),
                    None => self.connected[user as usize] = false,
                }
            }
        }
        for r in &self.raw {
            let mut buttons = vec![false; r.buttons];
            let mut switches = vec![GameControllerSwitchPosition::Center; r.switches];
            let mut axes = vec![0.5f64; r.axes];
            if r.controller
                .GetCurrentReading(&mut buttons, &mut switches, &mut axes)
                .is_err()
            {
                continue;
            }
            // Axes are reported in [0, 1]; each hat becomes four buttons
            // (up, down, left, right) after the device's own buttons.
            let a: Vec<f64> = axes.iter().map(|v| v * 2.0 - 1.0).collect();
            let mut b: Vec<(bool, bool, f64)> = buttons.into_iter().map(digital).collect();
            for s in &switches {
                // Center, Up, UpRight, Right, DownRight, Down, DownLeft,
                // Left, UpLeft.
                let p = s.0;
                b.push(digital(matches!(p, 1 | 2 | 8)));
                b.push(digital(matches!(p, 4..=6)));
                b.push(digital(matches!(p, 6..=8)));
                b.push(digital(matches!(p, 2..=4)));
            }
            out.push(RawPad {
                key: r.key.clone(),
                id: r.id.clone(),
                standard: false,
                axes: a,
                buttons: b,
                dual_rumble: false,
                trigger_rumble: false,
            });
        }
    }

    fn rumble(&mut self, key: &str, strong: f64, weak: f64, _left: f64, _right: f64) {
        if let (Some(x), Some(user)) = (
            &self.xinput,
            key.strip_prefix("xinput:")
                .and_then(|u| u.parse::<u32>().ok()),
        ) {
            x.rumble(user, strong, weak);
        }
    }
}
