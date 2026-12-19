//! Gamepads for the Gamepad API (<https://w3c.github.io/gamepad/>): the
//! browser reads the pads (Windows: XInput, and Windows.Gaming.Input for
//! pads XInput does not see; Linux: evdev; macOS: not done yet, no pads)
//! on a thread of its own while any tab asked for them
//! (`PageRequest::Gamepads`), and sends the focused window's active tab a
//! snapshot whenever a pad changes.
//!
//! A pad is exposed only after a gamepad user gesture (a pressed button or
//! an axis moved by more than half its range), as the specification asks,
//! so a page cannot list the pads of a user who did not touch one. Indices
//! are stable while a pad stays connected. Haptic effects
//! (`vibrationActuator.playEffect()`) come from the focused tab only and
//! drive the pad's rumble motors where the backend can (XInput and evdev
//! `FF_RUMBLE`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_bindings::gamepad::{GamepadEffect, GamepadSnapshot, MAX_GAMEPADS};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

/// How often the pads are read.
const POLL: Duration = Duration::from_millis(8);
/// How often the backend looks for pads that were plugged in or out.
const RESCAN: Duration = Duration::from_secs(1);
/// An axis must move this far from where it rested at connection (or a
/// button be pressed this far) for a gamepad user gesture.
const GESTURE: f64 = 0.5;

/// A pad as a backend reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct RawPad {
    /// The backend's key for the device (stable while connected).
    pub(super) key: String,
    /// The id the page sees.
    pub(super) id: String,
    /// Mapped to the standard layout.
    pub(super) standard: bool,
    /// Axes in [-1, 1].
    pub(super) axes: Vec<f64>,
    /// Buttons: (pressed, touched, value).
    pub(super) buttons: Vec<(bool, bool, f64)>,
    /// Two rumble motors.
    pub(super) dual_rumble: bool,
    /// Trigger motors.
    pub(super) trigger_rumble: bool,
}

/// A platform's pads.
pub(super) trait Backend {
    /// Looks for pads plugged in or out.
    fn rescan(&mut self);
    /// Reads every connected pad.
    fn poll(&mut self, out: &mut Vec<RawPad>);
    /// Sets the rumble motors of pad `key` (all zero: off).
    fn rumble(&mut self, key: &str, strong: f64, weak: f64, left: f64, right: f64);
}

/// The backend of this platform (`None`: none here).
fn backend() -> Option<Box<dyn Backend>> {
    #[cfg(windows)]
    {
        Some(Box::new(windows::Pads::new()))
    }
    #[cfg(target_os = "linux")]
    {
        Some(Box::new(linux::Pads::new()))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// A pad the reader thread knows.
struct Slot {
    key: String,
    /// The axes when it connected (a gesture moves away from them).
    rest: Vec<f64>,
    gestured: bool,
}

/// An effect waiting to start or playing.
struct Playing {
    index: u32,
    effect: GamepadEffect,
    start: Instant,
    end: Instant,
    started: bool,
}

#[derive(Default)]
struct Shared {
    /// The exposed pads, newest reading.
    pads: Vec<GamepadSnapshot>,
    /// Bumped when `pads` changes.
    version: u64,
    /// Effects to start (from the UI thread).
    effects: Vec<(u32, GamepadEffect)>,
}

struct Reader {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct State {
    /// Tabs that asked for the pads.
    watching: HashSet<u64>,
    reader: Option<Reader>,
    /// The version each tab was last sent.
    sent: HashMap<u64, u64>,
}

thread_local! {
    // The UI thread's.
    static STATE: std::cell::RefCell<State> = std::cell::RefCell::new(State::default());
}

fn lock(s: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Tab `tab` asked for the pads (`watch`) or no longer needs them.
pub(crate) fn watch(tab: u64, watch: bool, waker: &rustomium_renderer::Waker) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if watch {
            st.watching.insert(tab);
        } else {
            st.watching.remove(&tab);
            st.sent.remove(&tab);
        }
        if st.watching.is_empty() {
            st.reader = None;
        } else if st.reader.is_none() {
            st.reader = start(waker.clone());
        }
    });
}

/// Tab `tab` navigated or closed: the next document asks again.
pub(crate) fn tab_gone(tab: u64) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.watching.remove(&tab);
        st.sent.remove(&tab);
        if st.watching.is_empty() {
            st.reader = None;
        }
    });
}

/// The snapshot for `focused` (the focused window's active tab), if it
/// asked for the pads and has not seen the newest reading.
pub(crate) fn poll(focused: Option<u64>) -> Option<(u64, Vec<GamepadSnapshot>)> {
    let tab = focused?;
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.watching.contains(&tab) {
            return None;
        }
        let (version, pads) = {
            let shared = lock(&st.reader.as_ref()?.shared);
            (shared.version, shared.pads.clone())
        };
        if st.sent.get(&tab) == Some(&version) {
            return None;
        }
        st.sent.insert(tab, version);
        Some((tab, pads))
    })
}

/// `vibrationActuator.playEffect()` (or `reset()`) of tab `tab`: played if
/// the tab is the focused one.
pub(crate) fn effect(tab: u64, focused: Option<u64>, effect: GamepadEffect) {
    if focused != Some(tab) || !effect.valid() {
        return;
    }
    STATE.with(|s| {
        let st = s.borrow();
        if let Some(r) = &st.reader {
            lock(&r.shared).effects.push((effect.index, effect));
        }
    });
}

fn start(waker: rustomium_renderer::Waker) -> Option<Reader> {
    if !cfg!(any(windows, target_os = "linux")) {
        return None;
    }
    let shared = Arc::new(Mutex::new(Shared::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let (s, f) = (shared.clone(), stop.clone());
    std::thread::Builder::new()
        .name("rustomium-gamepads".into())
        // The backend lives on the thread (COM and devices are its own).
        .spawn(move || {
            if let Some(b) = backend() {
                run(b, &s, &f, &waker);
            }
        })
        .ok()?;
    Some(Reader { shared, stop })
}

/// The reader thread.
fn run(
    mut backend: Box<dyn Backend>,
    shared: &Mutex<Shared>,
    stop: &AtomicBool,
    waker: &rustomium_renderer::Waker,
) {
    let mut slots: Vec<Option<Slot>> = (0..MAX_GAMEPADS).map(|_| None).collect();
    let mut playing: Vec<Playing> = Vec::new();
    let mut last_scan: Option<Instant> = None;
    let mut raw = Vec::new();
    let mut last: Vec<GamepadSnapshot> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if last_scan.is_none_or(|t| now.duration_since(t) >= RESCAN) {
            backend.rescan();
            last_scan = Some(now);
        }
        raw.clear();
        backend.poll(&mut raw);
        let pads = expose(&mut slots, &raw);
        // Effects: newest per pad replaces the playing one.
        let new = std::mem::take(&mut lock(shared).effects);
        for (index, e) in new {
            playing.retain(|p| p.index != index);
            let start = now + Duration::from_millis(u64::from(e.start_delay_ms));
            playing.push(Playing {
                index,
                end: start + Duration::from_millis(u64::from(e.duration_ms)),
                start,
                effect: e,
                started: false,
            });
            // A zero effect (reset) stops the motors at once.
            if let Some(key) = slot_key(&slots, index) {
                backend.rumble(&key, 0.0, 0.0, 0.0, 0.0);
            }
        }
        playing.retain_mut(|p| {
            let Some(key) = slot_key(&slots, p.index) else {
                return false;
            };
            if now >= p.end {
                backend.rumble(&key, 0.0, 0.0, 0.0, 0.0);
                return false;
            }
            if !p.started && now >= p.start {
                p.started = true;
                let e = &p.effect;
                let (left, right) = if e.kind == "trigger-rumble" {
                    (e.left_trigger, e.right_trigger)
                } else {
                    (0.0, 0.0)
                };
                backend.rumble(&key, e.strong, e.weak, left, right);
            }
            true
        });
        if pads != last {
            {
                let mut s = lock(shared);
                s.pads = pads.clone();
                s.version += 1;
            }
            last = pads;
            waker();
        }
        std::thread::sleep(POLL);
    }
    for p in playing {
        if let Some(key) = slot_key(&slots, p.index) {
            backend.rumble(&key, 0.0, 0.0, 0.0, 0.0);
        }
    }
}

fn slot_key(slots: &[Option<Slot>], index: u32) -> Option<String> {
    slots
        .get(index as usize)?
        .as_ref()
        .filter(|s| s.gestured)
        .map(|s| s.key.clone())
}

/// Assigns the read pads to stable indices, tracks gestures, and returns
/// the pads that are exposed (had a gesture since they connected).
fn expose(slots: &mut [Option<Slot>], raw: &[RawPad]) -> Vec<GamepadSnapshot> {
    // Pads that went away free their slot.
    for s in slots.iter_mut() {
        if s.as_ref()
            .is_some_and(|slot| !raw.iter().any(|p| p.key == slot.key))
        {
            *s = None;
        }
    }
    let mut out = Vec::new();
    for p in raw {
        let index = match slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.key == p.key))
        {
            Some(i) => i,
            None => {
                let Some(i) = slots.iter().position(Option::is_none) else {
                    continue;
                };
                slots[i] = Some(Slot {
                    key: p.key.clone(),
                    rest: p.axes.clone(),
                    gestured: false,
                });
                i
            }
        };
        let Some(slot) = slots[index].as_mut() else {
            continue;
        };
        if !slot.gestured {
            let button = p.buttons.iter().any(|b| b.0 || b.2 > GESTURE);
            let axis = p
                .axes
                .iter()
                .zip(slot.rest.iter().chain(std::iter::repeat(&0.0)))
                .any(|(a, r)| (a - r).abs() > GESTURE);
            slot.gestured = button || axis;
        }
        if slot.gestured {
            out.push(GamepadSnapshot {
                index: index as u32,
                id: p
                    .id
                    .chars()
                    .take(rustomium_bindings::gamepad::MAX_ID)
                    .collect(),
                standard: p.standard,
                axes: p
                    .axes
                    .iter()
                    .take(rustomium_bindings::gamepad::MAX_AXES)
                    .map(|a| {
                        if a.is_finite() {
                            a.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        }
                    })
                    .collect(),
                buttons: p
                    .buttons
                    .iter()
                    .take(rustomium_bindings::gamepad::MAX_BUTTONS)
                    .map(|b| {
                        (
                            b.0,
                            b.1,
                            if b.2.is_finite() {
                                b.2.clamp(0.0, 1.0)
                            } else {
                                0.0
                            },
                        )
                    })
                    .collect(),
                dual_rumble: p.dual_rumble,
                trigger_rumble: p.trigger_rumble,
            });
        }
    }
    out
}

/// The standard mapping's id suffix, as Chrome writes it.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn id_for(name: &str, vendor: u16, product: u16, standard: bool) -> String {
    let name = name.trim();
    let name = if name.is_empty() { "Gamepad" } else { name };
    if standard {
        format!("{name} (STANDARD GAMEPAD Vendor: {vendor:04x} Product: {product:04x})")
    } else {
        format!("{name} (Vendor: {vendor:04x} Product: {product:04x})")
    }
}

/// Standard-mapping buttons: (pressed, touched, value) of a digital one.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn digital(down: bool) -> (bool, bool, f64) {
    (down, down, if down { 1.0 } else { 0.0 })
}

/// An analog button (a trigger): pressed beyond `threshold`.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn analog(value: f64, threshold: f64) -> (bool, bool, f64) {
    let v = value.clamp(0.0, 1.0);
    (v > threshold, v > 0.0, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(key: &str, axes: Vec<f64>, pressed: bool) -> RawPad {
        RawPad {
            key: key.into(),
            id: format!("pad {key}"),
            standard: true,
            axes,
            buttons: vec![digital(pressed)],
            dual_rumble: true,
            trigger_rumble: false,
        }
    }

    #[test]
    fn pads_are_exposed_after_a_gesture_with_stable_indices() {
        let mut slots: Vec<Option<Slot>> = (0..MAX_GAMEPADS).map(|_| None).collect();
        // A resting pad is not exposed.
        let a = pad("a", vec![0.0, -1.0], false);
        assert!(expose(&mut slots, std::slice::from_ref(&a)).is_empty());
        // A second pad gets the next index; a press exposes it.
        let b = pad("b", vec![0.0], true);
        let out = expose(&mut slots, &[a.clone(), b.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].index, out[0].id.as_str()), (1, "pad b"));
        // An axis moved more than half its range from its resting place
        // (a trigger resting at -1 does not count until it moves).
        let moved = pad("a", vec![0.0, -0.4], false);
        let out = expose(&mut slots, &[moved.clone(), b.clone()]);
        assert_eq!(out.iter().map(|p| p.index).collect::<Vec<_>>(), vec![0, 1]);
        // The first pad goes; the second keeps its index; a new pad takes
        // the free one.
        let c = pad("c", vec![1.0], true);
        let out = expose(&mut slots, &[b.clone(), c]);
        assert_eq!(
            out.iter()
                .map(|p| (p.index, p.id.clone()))
                .collect::<Vec<_>>(),
            vec![(1, "pad b".to_owned()), (0, "pad c".to_owned())]
        );
        // Bad numbers never leave.
        let mut d = pad("b", vec![f64::NAN, 3.0], true);
        d.buttons = vec![(true, true, f64::INFINITY)];
        let out = expose(&mut slots, &[d]);
        assert_eq!(out[0].axes, vec![0.0, 1.0]);
        assert_eq!(out[0].buttons, vec![(true, true, 0.0)]);
        assert!(out[0].valid());
    }

    #[test]
    fn ids_follow_chrome() {
        assert_eq!(
            id_for("Wireless Controller", 0x054c, 0x09cc, false),
            "Wireless Controller (Vendor: 054c Product: 09cc)"
        );
        assert_eq!(
            id_for(" ", 0x045e, 0x028e, true),
            "Gamepad (STANDARD GAMEPAD Vendor: 045e Product: 028e)"
        );
    }
}
