//! The frame clock: wakes the renderer loop punctually for a rendering
//! opportunity.
//!
//! The loop waits for its next event with a timeout (`recv_timeout`),
//! which ends on the OS timer tick: on Windows 1 ms at best (with
//! `timeBeginPeriod`, see `FineTimers`), plus the timeout's rounding up
//! to whole milliseconds. Frames then started 0–2 ms after they were due,
//! a different amount each frame, and a page timing its frames with
//! `performance.now()` measured 16.67 ms ± 2 ms: MotionMark counts a frame
//! longer than 17.24 ms (58 fps) as missed, so a fifth of the frames of a
//! page rendering in 5 ms were "missed" and its ramp broke at complexity
//! 2–40 depending on the run.
//!
//! The clock is a thread that sleeps until the frame's due time on a
//! high-resolution timer (`rustomium_ipc::os::sleep_until_precise`) and
//! then sends [`Event::FrameDue`] into the loop's queue, which wakes the
//! loop at once (a thread wake, not a timer). The loop keeps its own
//! timeout as a backstop. The thread is started for the first frame
//! deadline (a page that never animates has none) and blocks on a
//! condition variable while no frame is pending: an idle page costs
//! nothing, an animating one one timer wake-up and one thread hop per
//! frame.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::loader::Event;

/// Frame deadlines further away than this are left to the loop's own
/// timeout (only near ones are armed: a deadline moves as the page
/// changes, and a far one would most likely be replaced).
const ARM_BELOW: Duration = Duration::from_millis(50);

#[derive(Default)]
struct State {
    /// The next wake-up to deliver.
    due: Option<Instant>,
    /// The loop ended.
    stop: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

pub(super) struct FrameClock {
    events: Sender<Event>,
    /// Set once the thread runs.
    shared: Option<Arc<Shared>>,
    /// The last deadline armed (each is armed once).
    armed: Option<Instant>,
    /// The thread could not be started: the loop's timeout alone.
    failed: bool,
}

impl FrameClock {
    /// `RUSTOMIUM_FRAME_CLOCK=0` turns the clock off (the loop's timeout
    /// alone, for comparisons).
    pub(super) fn new(events: Sender<Event>) -> Self {
        Self {
            events,
            shared: None,
            armed: None,
            failed: std::env::var_os("RUSTOMIUM_FRAME_CLOCK").is_some_and(|v| v == "0"),
        }
    }

    /// Asks for a wake-up at `due`, the next rendering opportunity.
    /// Returns whether the loop needs no other timer for it: the clock
    /// wakes it (or `due` has passed).
    pub(super) fn arm(&mut self, due: Instant) -> bool {
        if self.failed {
            return false;
        }
        if self.armed == Some(due) {
            return true;
        }
        let now = Instant::now();
        if due <= now {
            return true;
        }
        if due - now > ARM_BELOW {
            return false;
        }
        let Some(shared) = self.shared() else {
            return false;
        };
        shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .due = Some(due);
        shared.wake.notify_one();
        self.armed = Some(due);
        true
    }

    fn shared(&mut self) -> Option<&Arc<Shared>> {
        if self.shared.is_none() {
            let shared = Arc::new(Shared::default());
            let thread = shared.clone();
            let events = self.events.clone();
            let started = std::thread::Builder::new()
                .name("rustomium-frame-clock".into())
                .spawn(move || run(&thread, &events));
            if started.is_err() {
                self.failed = true;
                return None;
            }
            self.shared = Some(shared);
        }
        self.shared.as_ref()
    }
}

impl Drop for FrameClock {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .stop = true;
            shared.wake.notify_one();
        }
    }
}

/// The clock thread: sleeps until each armed deadline, then wakes the
/// loop. A deadline armed while it sleeps is taken after this wake-up
/// (an earlier one is then late by the rest of this sleep and is caught
/// by the loop's timeout; deadlines rarely move earlier).
fn run(shared: &Shared, events: &Sender<Event>) {
    loop {
        let due = {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if state.stop {
                    return;
                }
                if let Some(due) = state.due.take() {
                    break due;
                }
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        rustomium_ipc::os::sleep_until_precise(due);
        if events.send(Event::FrameDue).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_the_loop_when_the_frame_is_due() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut clock = FrameClock::new(tx);
        // Past and far deadlines are left to the loop's timeout.
        clock.arm(Instant::now() - Duration::from_millis(1));
        clock.arm(Instant::now() + Duration::from_secs(1));
        assert!(clock.shared.is_none());
        for _ in 0..3 {
            let due = Instant::now() + Duration::from_millis(8);
            clock.arm(due);
            // Armed once per deadline.
            clock.arm(due);
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Ok(Event::FrameDue)
            ));
            assert!(Instant::now() >= due);
        }
        assert!(rx.try_recv().is_err());
    }
}
