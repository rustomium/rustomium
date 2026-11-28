//! OS state that page APIs report and sandboxed renderers cannot read
//! themselves: the keyboard layout (`navigator.keyboard.getLayoutMap()`)
//! and the battery (`navigator.getBattery()`). The browser (or the
//! embedder, `rustomium-webview`) calls these and answers the renderer's
//! [`PageRequest::KeyboardLayout`](crate::protocol::PageRequest::KeyboardLayout)
//! and [`PageRequest::Battery`](crate::protocol::PageRequest::Battery).

use crate::protocol::BatteryInfo;

/// The writing system keys of a keyboard layout map, as Chrome lists them
/// (`KeyboardEvent.code`, with the PC/AT set 1 scan code of the key).
///
/// <https://wicg.github.io/keyboard-map/#keyboardlayoutmap-interface>,
/// <https://w3c.github.io/uievents-code/#key-alphanumeric-writing-system>
pub const WRITING_SYSTEM_KEYS: &[(&str, u16)] = &[
    ("Backquote", 0x29),
    ("Digit1", 0x02),
    ("Digit2", 0x03),
    ("Digit3", 0x04),
    ("Digit4", 0x05),
    ("Digit5", 0x06),
    ("Digit6", 0x07),
    ("Digit7", 0x08),
    ("Digit8", 0x09),
    ("Digit9", 0x0a),
    ("Digit0", 0x0b),
    ("Minus", 0x0c),
    ("Equal", 0x0d),
    ("IntlYen", 0x7d),
    ("KeyQ", 0x10),
    ("KeyW", 0x11),
    ("KeyE", 0x12),
    ("KeyR", 0x13),
    ("KeyT", 0x14),
    ("KeyY", 0x15),
    ("KeyU", 0x16),
    ("KeyI", 0x17),
    ("KeyO", 0x18),
    ("KeyP", 0x19),
    ("BracketLeft", 0x1a),
    ("BracketRight", 0x1b),
    ("Backslash", 0x2b),
    ("KeyA", 0x1e),
    ("KeyS", 0x1f),
    ("KeyD", 0x20),
    ("KeyF", 0x21),
    ("KeyG", 0x22),
    ("KeyH", 0x23),
    ("KeyJ", 0x24),
    ("KeyK", 0x25),
    ("KeyL", 0x26),
    ("Semicolon", 0x27),
    ("Quote", 0x28),
    ("IntlBackslash", 0x56),
    ("KeyZ", 0x2c),
    ("KeyX", 0x2d),
    ("KeyC", 0x2e),
    ("KeyV", 0x2f),
    ("KeyB", 0x30),
    ("KeyN", 0x31),
    ("KeyM", 0x32),
    ("Comma", 0x33),
    ("Period", 0x34),
    ("Slash", 0x35),
    ("IntlRo", 0x73),
];

/// The US QWERTY layout (where the OS layout is not known).
pub fn us_layout() -> Vec<(String, String)> {
    const US: &str = "`1234567890-=\0qwertyuiop[]\\asdfghjkl;'\\zxcvbnm,./\0";
    WRITING_SYSTEM_KEYS
        .iter()
        .zip(US.chars())
        .filter(|(_, c)| *c != '\0')
        .map(|((code, _), c)| ((*code).to_owned(), c.to_string()))
        .collect()
}

/// Whether `layout` types Latin letters and digits (Chrome reports the
/// first such layout the user has, so a Cyrillic or Greek layout's user
/// gets the Latin one they switch to).
pub fn is_ascii_capable(layout: &[(String, String)]) -> bool {
    WRITING_SYSTEM_KEYS
        .iter()
        .filter(|(code, _)| code.starts_with("Key") || code.starts_with("Digit"))
        .all(|(code, _)| {
            layout
                .iter()
                .find(|(c, _)| c == code)
                .is_some_and(|(_, k)| k.chars().all(|ch| ch.is_ascii_graphic()))
        })
}

/// The keyboard layout of the user: `KeyboardEvent.code` → the key's
/// character without modifiers (a dead key gives its spacing character),
/// for the writing system keys the layout has. Windows: the active layout
/// of the calling thread (call it on the UI thread), or the first
/// ASCII-capable layout installed if it is not ASCII-capable, as Chrome
/// does. Elsewhere: US QWERTY.
pub fn keyboard_layout() -> Vec<(String, String)> {
    let scans: Vec<u16> = WRITING_SYSTEM_KEYS.iter().map(|&(_, s)| s).collect();
    let layouts: Vec<Vec<(String, String)>> = rustomium_ipc::os::keyboard_layouts(&scans)
        .into_iter()
        .map(|chars| {
            WRITING_SYSTEM_KEYS
                .iter()
                .zip(chars)
                .filter_map(|(&(code, _), c)| Some((code.to_owned(), c?.to_string())))
                .collect()
        })
        .collect();
    if let Some(l) = layouts.iter().find(|l| is_ascii_capable(l)) {
        return l.clone();
    }
    match layouts.into_iter().next() {
        Some(l) if !l.is_empty() => l,
        _ => us_layout(),
    }
}

/// The battery status (a desktop's without a battery: charging, full).
pub fn battery() -> BatteryInfo {
    rustomium_ipc::os::power_status().map_or(BatteryInfo::NO_BATTERY, |s| {
        battery_from_power_status(s.ac_line, s.battery_flag, s.life_percent, s.life_seconds)
    })
}

/// Chrome's battery status from Windows' power status
/// (`GetSystemPowerStatus`: `ACLineStatus` 0 offline, 1 online, 255
/// unknown; `BatteryFlag` 128: no battery, 255 unknown; percent and
/// seconds 255 / `u32::MAX` unknown).
pub fn battery_from_power_status(
    ac_line: u8,
    battery_flag: u8,
    life_percent: u8,
    life_seconds: u32,
) -> BatteryInfo {
    if battery_flag != 255 && battery_flag & 128 != 0 {
        return BatteryInfo::NO_BATTERY;
    }
    let charging = ac_line != 0;
    let level_percent = life_percent.min(100);
    let (charging_time, discharging_time) = if charging {
        // Full: 0; charging: unknown (Windows does not tell).
        (if level_percent >= 100 { Some(0) } else { None }, None)
    } else {
        (None, (life_seconds != u32::MAX).then_some(life_seconds))
    };
    BatteryInfo {
        charging,
        charging_time,
        discharging_time,
        level_percent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_layout_has_chromes_keys() {
        let l = us_layout();
        // Chrome reports 48 keys for US QWERTY (no IntlYen, IntlRo).
        assert_eq!(l.len(), 48);
        let get = |c: &str| l.iter().find(|(k, _)| k == c).map(|(_, v)| v.as_str());
        assert_eq!(get("KeyQ"), Some("q"));
        assert_eq!(get("Backquote"), Some("`"));
        assert_eq!(get("IntlBackslash"), Some("\\"));
        assert_eq!(get("Slash"), Some("/"));
        assert_eq!(get("IntlRo"), None);
        assert!(is_ascii_capable(&l));
    }

    #[test]
    fn cyrillic_layout_is_not_ascii_capable() {
        let mut l = us_layout();
        l.iter_mut().find(|(k, _)| k == "KeyQ").expect("KeyQ").1 = "й".into();
        assert!(!is_ascii_capable(&l));
    }

    #[test]
    fn battery_like_chrome() {
        // A desktop: no battery.
        assert_eq!(
            battery_from_power_status(1, 128, 255, u32::MAX),
            BatteryInfo::NO_BATTERY
        );
        // A laptop on battery, 3600 s left.
        let b = battery_from_power_status(0, 1, 57, 3600);
        assert_eq!(
            b,
            BatteryInfo {
                charging: false,
                charging_time: None,
                discharging_time: Some(3600),
                level_percent: 57
            }
        );
        // Charging, not full: the charging time is unknown.
        let b = battery_from_power_status(1, 8, 80, u32::MAX);
        assert_eq!(
            (b.charging, b.charging_time, b.discharging_time),
            (true, None, None)
        );
        // On AC, full.
        let b = battery_from_power_status(1, 1, 100, u32::MAX);
        assert_eq!(
            (b.charging, b.charging_time, b.level_percent),
            (true, Some(0), 100)
        );
        // Unknown percentage: full.
        assert_eq!(
            battery_from_power_status(0, 255, 255, u32::MAX).level_percent,
            100
        );
    }
}
