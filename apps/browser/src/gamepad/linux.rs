//! Gamepads on Linux: evdev (`/dev/input/event*`, readable by the logged-in
//! user for joysticks through logind's `uaccess`). A device with the
//! kernel's gamepad buttons (`BTN_SOUTH`, `BTN_EAST`) and sticks is read
//! in the standard mapping (the kernel's positional button names; Microsoft
//! pads, whose driver names X and Y the other way round, are swapped back);
//! other joysticks in their own button and axis order. The state is read
//! with `EVIOCGKEY` / `EVIOCGABS` at each poll, so no event is lost to a
//! full queue. Rumble uses an `FF_RUMBLE` effect where the driver has one.

#![allow(unsafe_code)]

use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use super::{Backend, RawPad, analog, digital};

const EV_KEY: u8 = 0x01;
const EV_ABS: u8 = 0x03;
const EV_FF: u16 = 0x15;
const FF_RUMBLE: u16 = 0x50;
/// Bytes of a key bitmap (`KEY_MAX` 0x2ff).
const KEY_BYTES: usize = 0x300 / 8;
/// Bytes of an axis bitmap (`ABS_MAX` 0x3f).
const ABS_BYTES: usize = 0x40 / 8;

const BTN_JOYSTICK: u16 = 0x120;
const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

/// `_IOC(dir, 'E', nr, size)`.
fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | (u64::from(b'E') << 8) | nr
}
const READ: u64 = 2;
const WRITE: u64 = 1;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// `struct ff_effect` on 64-bit systems (the union is 32 bytes and
/// 8-byte aligned there).
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct FfEffect {
    kind: u16,
    id: i16,
    direction: u16,
    trigger_button: u16,
    trigger_interval: u16,
    replay_length: u16,
    replay_delay: u16,
    _pad: u16,
    /// `ff_rumble_effect { strong_magnitude, weak_magnitude }` first.
    u: [u64; 4],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct InputEvent {
    sec: libc::time_t,
    usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

/// `ioctl(fd, request, out)` reading into `out`; whether it succeeded.
fn ioctl_read<T>(fd: i32, request: u64, out: &mut T) -> bool {
    // SAFETY: `out` is a valid, writable `T` of exactly the size encoded
    // in `request` (every caller builds the request from
    // `size_of::<T>()` or the buffer's length).
    unsafe { libc::ioctl(fd, request as _, out as *mut T) >= 0 }
}

fn bit(bits: &[u8], n: u16) -> bool {
    bits.get(usize::from(n / 8))
        .is_some_and(|b| b & (1 << (n % 8)) != 0)
}

/// Where a standard button comes from.
#[derive(Debug, Clone, Copy)]
enum Src {
    Key(u16),
    /// An analog axis read as a trigger, else a key.
    Trigger(u16, u16),
    /// A hat axis direction (axis, negative side), else a key.
    Hat(u16, bool, u16),
    None,
}

struct Device {
    key: String,
    file: std::fs::File,
    id: String,
    standard: bool,
    keys: [u8; KEY_BYTES],
    abs: Vec<(u16, AbsInfo)>,
    /// Standard mapping: the 17 buttons and 4 axes.
    buttons: Vec<Src>,
    axes: Vec<u16>,
    rumble: bool,
    effect: Option<i16>,
}

impl Device {
    fn open(path: &std::path::Path) -> Option<Device> {
        let open = |write: bool| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(write)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)
        };
        let (file, writable) = match open(true) {
            Ok(f) => (f, true),
            Err(_) => (open(false).ok()?, false),
        };
        let fd = file.as_raw_fd();
        let mut keys = [0u8; KEY_BYTES];
        if !ioctl_read(
            fd,
            ioc(READ, 0x20 + u64::from(EV_KEY), KEY_BYTES),
            &mut keys,
        ) {
            return None;
        }
        let mut absbits = [0u8; ABS_BYTES];
        ioctl_read(
            fd,
            ioc(READ, 0x20 + u64::from(EV_ABS), ABS_BYTES),
            &mut absbits,
        );
        // Joysticks and pads only (not keyboards, mice, touchpads or a
        // pad's motion sensors).
        let pad = (BTN_JOYSTICK..BTN_JOYSTICK + 16).any(|k| bit(&keys, k))
            || (BTN_SOUTH..=BTN_THUMBR).any(|k| bit(&keys, k));
        if !pad {
            return None;
        }
        let mut abs = Vec::new();
        for code in 0..0x28u16 {
            if !bit(&absbits, code) {
                continue;
            }
            let mut info = AbsInfo::default();
            if ioctl_read(
                fd,
                ioc(READ, 0x40 + u64::from(code), std::mem::size_of::<AbsInfo>()),
                &mut info,
            ) && info.maximum > info.minimum
            {
                abs.push((code, info));
            }
        }
        let mut name = [0u8; 128];
        ioctl_read(fd, ioc(READ, 0x06, name.len()), &mut name);
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let name = String::from_utf8_lossy(&name[..end]).into_owned();
        let mut ident = InputId::default();
        ioctl_read(
            fd,
            ioc(READ, 0x02, std::mem::size_of::<InputId>()),
            &mut ident,
        );
        let has_abs = |c: u16| abs.iter().any(|(a, _)| *a == c);
        let standard =
            bit(&keys, BTN_SOUTH) && bit(&keys, BTN_EAST) && has_abs(ABS_X) && has_abs(ABS_Y);
        // Microsoft's xpad driver reports X as BTN_X (= BTN_NORTH) and Y
        // as BTN_Y (= BTN_WEST), although X is the left button.
        let (left, top) = if ident.vendor == 0x045e {
            (BTN_NORTH, BTN_WEST)
        } else {
            (BTN_WEST, BTN_NORTH)
        };
        let trigger = |a: u16, k: u16| {
            if has_abs(a) {
                Src::Trigger(a, k)
            } else {
                Src::Key(k)
            }
        };
        let hat = |a: u16, neg: bool, k: u16| {
            if bit(&keys, k) || !has_abs(a) {
                Src::Key(k)
            } else {
                Src::Hat(a, neg, k)
            }
        };
        let (buttons, axes) = if standard {
            (
                vec![
                    Src::Key(BTN_SOUTH),
                    Src::Key(BTN_EAST),
                    Src::Key(left),
                    Src::Key(top),
                    Src::Key(BTN_TL),
                    Src::Key(BTN_TR),
                    trigger(ABS_Z, BTN_TL2),
                    trigger(ABS_RZ, BTN_TR2),
                    Src::Key(BTN_SELECT),
                    Src::Key(BTN_START),
                    Src::Key(BTN_THUMBL),
                    Src::Key(BTN_THUMBR),
                    hat(ABS_HAT0Y, true, BTN_DPAD_UP),
                    hat(ABS_HAT0Y, false, BTN_DPAD_DOWN),
                    hat(ABS_HAT0X, true, BTN_DPAD_LEFT),
                    hat(ABS_HAT0X, false, BTN_DPAD_RIGHT),
                    if bit(&keys, BTN_MODE) {
                        Src::Key(BTN_MODE)
                    } else {
                        Src::None
                    },
                ],
                vec![ABS_X, ABS_Y, ABS_RX, ABS_RY],
            )
        } else {
            (
                (BTN_JOYSTICK..=0x2ff)
                    .filter(|&k| bit(&keys, k) && !(0x140..0x220).contains(&k))
                    .take(64)
                    .map(Src::Key)
                    .collect(),
                abs.iter().map(|(c, _)| *c).collect(),
            )
        };
        let mut ffbits = [0u8; 16];
        let rumble = cfg!(target_pointer_width = "64")
            && writable
            && ioctl_read(
                fd,
                ioc(READ, 0x20 + u64::from(EV_FF), ffbits.len()),
                &mut ffbits,
            )
            && bit(&ffbits, FF_RUMBLE);
        Some(Device {
            key: format!(
                "evdev:{}:{:04x}:{:04x}",
                path.display(),
                ident.vendor,
                ident.product
            ),
            file,
            id: super::id_for(&name, ident.vendor, ident.product, standard),
            standard,
            keys: [0; KEY_BYTES],
            abs,
            buttons,
            axes,
            rumble,
            effect: None,
        })
    }

    /// Reads the current state; `false` if the device is gone.
    fn read(&mut self) -> bool {
        let fd = self.file.as_raw_fd();
        if !ioctl_read(fd, ioc(READ, 0x18, KEY_BYTES), &mut self.keys) {
            return false;
        }
        for (code, info) in &mut self.abs {
            let mut i = AbsInfo::default();
            if ioctl_read(
                fd,
                ioc(
                    READ,
                    0x40 + u64::from(*code),
                    std::mem::size_of::<AbsInfo>(),
                ),
                &mut i,
            ) {
                info.value = i.value;
            }
        }
        true
    }

    fn info(&self, code: u16) -> Option<&AbsInfo> {
        self.abs.iter().find(|(c, _)| *c == code).map(|(_, i)| i)
    }

    /// Axis `code` in [-1, 1].
    fn axis(&self, code: u16) -> f64 {
        self.info(code).map_or(0.0, |i| {
            let span = f64::from(i.maximum) - f64::from(i.minimum);
            (2.0 * (f64::from(i.value) - f64::from(i.minimum)) / span - 1.0).clamp(-1.0, 1.0)
        })
    }

    fn pad(&self) -> RawPad {
        let key = |k: u16| bit(&self.keys, k);
        let buttons = self
            .buttons
            .iter()
            .map(|s| match *s {
                Src::Key(k) => digital(key(k)),
                Src::Trigger(a, _) => analog((self.axis(a) + 1.0) / 2.0, 0.1),
                Src::Hat(a, neg, _) => {
                    let v = self.axis(a);
                    digital(if neg { v < -0.5 } else { v > 0.5 })
                }
                Src::None => digital(false),
            })
            .collect();
        RawPad {
            key: self.key.clone(),
            id: self.id.clone(),
            standard: self.standard,
            axes: self.axes.iter().map(|&a| self.axis(a)).collect(),
            buttons,
            dual_rumble: self.rumble,
            trigger_rumble: false,
        }
    }

    #[cfg(target_pointer_width = "64")]
    fn rumble(&mut self, strong: f64, weak: f64) {
        if !self.rumble {
            return;
        }
        let fd = self.file.as_raw_fd();
        let mut e = FfEffect {
            kind: FF_RUMBLE,
            id: self.effect.unwrap_or(-1),
            // The effect lasts until it is replaced or stopped.
            replay_length: 0,
            ..FfEffect::default()
        };
        let s = (strong.clamp(0.0, 1.0) * 65535.0) as u64;
        let w = (weak.clamp(0.0, 1.0) * 65535.0) as u64;
        e.u[0] = s | (w << 16);
        // SAFETY: `e` is a valid `struct ff_effect` of the size encoded in
        // the request; the kernel writes the effect id back into it.
        let ok = unsafe {
            libc::ioctl(
                fd,
                ioc(WRITE, 0x80, std::mem::size_of::<FfEffect>()) as _,
                &mut e as *mut FfEffect,
            )
        } >= 0;
        if !ok {
            return;
        }
        self.effect = Some(e.id);
        let ev = InputEvent {
            kind: EV_FF,
            code: e.id as u16,
            value: i32::from(s > 0 || w > 0),
            ..InputEvent::default()
        };
        // SAFETY: writes one `struct input_event` from a valid value.
        unsafe {
            libc::write(
                fd,
                (&ev as *const InputEvent).cast(),
                std::mem::size_of::<InputEvent>(),
            );
        }
    }

    #[cfg(not(target_pointer_width = "64"))]
    fn rumble(&mut self, _strong: f64, _weak: f64) {}
}

pub(super) struct Pads {
    devices: Vec<Device>,
    /// Event devices that are not pads (keyboards, mice, sensors): not
    /// opened again while they exist.
    others: std::collections::HashSet<std::path::PathBuf>,
}

impl Pads {
    pub(super) fn new() -> Pads {
        Pads {
            devices: Vec::new(),
            others: std::collections::HashSet::new(),
        }
    }
}

impl Backend for Pads {
    fn rescan(&mut self) {
        let Ok(dir) = std::fs::read_dir("/dev/input") else {
            return;
        };
        let mut paths: Vec<std::path::PathBuf> = dir
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("event"))
            })
            .collect();
        paths.sort();
        self.others.retain(|o| paths.contains(o));
        for p in paths {
            if self.others.contains(&p) {
                continue;
            }
            let prefix = format!("evdev:{}:", p.display());
            if self.devices.iter().any(|d| d.key.starts_with(&prefix)) {
                continue;
            }
            if self.devices.len() >= rustomium_bindings::gamepad::MAX_GAMEPADS {
                break;
            }
            match Device::open(&p) {
                Some(d) => self.devices.push(d),
                None => {
                    self.others.insert(p);
                }
            }
        }
    }

    fn poll(&mut self, out: &mut Vec<RawPad>) {
        self.devices.retain_mut(Device::read);
        out.extend(self.devices.iter().map(Device::pad));
    }

    fn rumble(&mut self, key: &str, strong: f64, weak: f64, _left: f64, _right: f64) {
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == key) {
            d.rumble(strong, weak);
        }
    }
}
