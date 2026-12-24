//! Whether the user is there, for pages with an `IdleDetector` that have
//! the permission (<https://wicg.github.io/idle-detection/>): how long ago
//! the last input was, and whether the screen is locked. Windows only. A
//! thread looks while a detector runs.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rustomium_bindings::desktop::IdleState;

/// How often it looks.
const PERIOD: Duration = Duration::from_secs(1);

/// A detector: its tab, renderer and number.
type Detector = (u64, u64, u64);

struct Watch {
    after: Duration,
    told: Option<IdleState>,
}

#[derive(Default)]
struct State {
    detectors: HashMap<Detector, Watch>,
    running: bool,
    ready: Vec<(Detector, IdleState)>,
}

impl State {
    /// Tells the detectors for which something changed.
    fn look(&mut self, since: Duration, locked: bool) -> bool {
        for (d, w) in &mut self.detectors {
            // (A locked screen is not an idle user by itself.)
            let now = IdleState {
                idle: since >= w.after,
                locked,
            };
            if w.told.replace(now) != Some(now) {
                self.ready.push((*d, now));
            }
        }
        !self.ready.is_empty()
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    f(state.get_or_insert_with(State::default))
}

/// Whether this system tells.
pub(crate) fn available() -> bool {
    cfg!(windows)
}

/// Starts detector `id` of `renderer` in `tab`: idle `after` so long.
pub(crate) fn watch(
    (tab, renderer, id): Detector,
    after: Duration,
    waker: &rustomium_renderer::Waker,
) {
    let start = with(|s| {
        s.detectors
            .insert((tab, renderer, id), Watch { after, told: None });
        !std::mem::replace(&mut s.running, true)
    });
    if !start {
        return;
    }
    let waker = waker.clone();
    let run = move || {
        loop {
            let (since, locked) = os::now();
            let changed = with(|s| {
                s.running = !s.detectors.is_empty();
                s.running.then(|| s.look(since, locked))
            });
            match changed {
                None => return,
                Some(true) => waker(),
                Some(false) => {}
            }
            std::thread::sleep(PERIOD);
        }
    };
    let spawned = std::thread::Builder::new()
        .name("rustomium-idle".into())
        .spawn(run);
    if spawned.is_err() {
        with(|s| s.running = false);
    }
}

/// Detector `id` stops.
pub(crate) fn stop(detector: Detector) {
    with(|s| s.detectors.remove(&detector));
}

/// The page of `tab` is gone.
pub(crate) fn gone(tab: u64) {
    with(|s| s.detectors.retain(|(t, ..), _| *t != tab));
}

/// What changed, for the renderers.
pub(crate) fn poll() -> Vec<(Detector, IdleState)> {
    with(|s| std::mem::take(&mut s.ready))
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    use std::time::Duration;

    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory,
        WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    /// The time since the last input, and whether the screen is locked.
    pub(super) fn now() -> (Duration, bool) {
        let mut last = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: `last` is a LASTINPUTINFO with its size set.
        let known = unsafe { GetLastInputInfo(&mut last) } != 0;
        // SAFETY: no arguments.
        let tick = unsafe { GetTickCount() };
        let since = if known {
            tick.wrapping_sub(last.dwTime)
        } else {
            0
        };
        (Duration::from_millis(u64::from(since)), locked())
    }

    fn locked() -> bool {
        let mut buffer = std::ptr::null_mut();
        let mut size = 0u32;
        // SAFETY: out pointers to locals; on success `buffer` holds `size`
        // bytes, to be freed with WTSFreeMemory.
        let ok = unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buffer,
                &mut size,
            )
        };
        if ok == 0 || buffer.is_null() {
            return false;
        }
        let mut locked = false;
        if size as usize >= size_of::<WTSINFOEXW>() {
            // SAFETY: the buffer holds a WTSINFOEXW (read unaligned); its
            // union has one member at level 1.
            locked = unsafe {
                let info = buffer.cast::<WTSINFOEXW>().read_unaligned();
                info.Level == 1
                    && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
            };
        }
        // SAFETY: the buffer of the call above, freed once.
        unsafe { WTSFreeMemory(buffer.cast()) };
        locked
    }
}

#[cfg(not(windows))]
mod os {
    pub(super) fn now() -> (std::time::Duration, bool) {
        (std::time::Duration::ZERO, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detectors_hear_of_changes_only() {
        let mut s = State::default();
        let watch = |secs| Watch {
            after: Duration::from_secs(secs),
            told: None,
        };
        s.detectors.insert((1, 1, 1), watch(60));
        s.detectors.insert((2, 2, 1), watch(120));
        let mut heard = |since, locked| {
            s.look(Duration::from_secs(since), locked);
            let mut l = std::mem::take(&mut s.ready);
            l.sort_by_key(|(d, _)| *d);
            l.into_iter()
                .map(|(d, i)| (d.0, i.idle, i.locked))
                .collect::<Vec<_>>()
        };
        assert_eq!(heard(0, false), [(1, false, false), (2, false, false)]);
        assert_eq!(heard(30, false), []);
        assert_eq!(heard(61, false), [(1, true, false)]);
        assert_eq!(heard(62, true), [(1, true, true), (2, false, true)]);
        assert_eq!(heard(1, false), [(1, false, false), (2, false, false)]);
    }
}
