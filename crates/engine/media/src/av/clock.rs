//! The media clock a player's video thread paces frames by
//! (docs/design-media.md §5.4).
//!
//! The control thread owns playback time: with an audio track it is the
//! audio clock (the audio service's position in the PCM ring), without one
//! a wall clock. Either way it publishes it here as an anchor (media time,
//! the [`Instant`] it was taken, rate, running), which the video thread
//! extrapolates without locking anything else. The audio clock advances in
//! mixer-period steps, so it is followed only when it drifts by more than
//! [`MAX_DRIFT`]: frames stay evenly paced.
//!
//! Every seek and every loop starts a new *epoch*; frames carry the epoch
//! they were demuxed in, so a frame from before a seek or from the next
//! loop iteration is never compared with the wrong timeline.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The anchor is moved to the audio clock when they differ by more than
/// this.
pub(crate) const MAX_DRIFT: f64 = 0.015;

#[derive(Debug, Clone, Copy)]
struct Anchor {
    time: f64,
    at: Instant,
    rate: f64,
    running: bool,
    epoch: u64,
}

impl Anchor {
    fn time(&self, now: Instant) -> f64 {
        if self.running {
            self.time + now.saturating_duration_since(self.at).as_secs_f64() * self.rate
        } else {
            self.time
        }
    }
}

/// A reading of the clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Now {
    /// Media time, seconds.
    pub time: f64,
    /// The timeline (bumped by seeks and loops).
    pub epoch: u64,
    /// Time advances.
    pub running: bool,
    /// Media seconds per wall second.
    pub rate: f64,
}

impl Now {
    /// Wall time until media time `t` (zero if passed; `None` if the clock
    /// is stopped).
    pub(crate) fn until(&self, t: f64) -> Option<Duration> {
        if !self.running {
            return None;
        }
        let secs = ((t - self.time) / self.rate.max(1e-3)).max(0.0);
        Some(Duration::from_secs_f64(secs.min(3600.0)))
    }
}

/// The shared clock of one load.
#[derive(Debug)]
pub(crate) struct MediaClock {
    anchor: Mutex<Anchor>,
}

impl MediaClock {
    /// A stopped clock at 0 playing at `rate`.
    pub(crate) fn new(rate: f64) -> MediaClock {
        MediaClock {
            anchor: Mutex::new(Anchor {
                time: 0.0,
                at: Instant::now(),
                rate,
                running: false,
                epoch: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Anchor> {
        self.anchor.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the clock.
    pub(crate) fn now(&self) -> Now {
        let a = *self.lock();
        Now {
            time: a.time(Instant::now()),
            epoch: a.epoch,
            running: a.running,
            rate: a.rate,
        }
    }

    /// The current epoch.
    pub(crate) fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Anchors at `time`, running or stopped.
    pub(crate) fn set(&self, time: f64, running: bool) {
        let mut a = self.lock();
        a.time = time;
        a.at = Instant::now();
        a.running = running;
    }

    /// Starts or stops the clock where it is; returns whether it changed.
    pub(crate) fn set_running(&self, running: bool) -> bool {
        let mut a = self.lock();
        if a.running == running {
            return false;
        }
        let now = Instant::now();
        a.time = a.time(now);
        a.at = now;
        a.running = running;
        true
    }

    /// Changes the rate from now on.
    pub(crate) fn set_rate(&self, rate: f64) {
        let mut a = self.lock();
        let now = Instant::now();
        a.time = a.time(now);
        a.at = now;
        a.rate = rate;
    }

    /// Follows the audio clock: re-anchors at `time` when the running state
    /// changes or the drift exceeds [`MAX_DRIFT`]. Returns whether it moved.
    pub(crate) fn follow(&self, time: f64, running: bool) -> bool {
        let mut a = self.lock();
        let now = Instant::now();
        if a.running == running && (a.time(now) - time).abs() <= MAX_DRIFT {
            return false;
        }
        a.time = time;
        a.at = now;
        a.running = running;
        true
    }

    /// A seek: a new epoch at `time`, stopped until playback resumes.
    pub(crate) fn seek(&self, time: f64) -> u64 {
        let mut a = self.lock();
        a.time = time;
        a.at = Instant::now();
        a.running = false;
        a.epoch += 1;
        a.epoch
    }

    /// A loop: the next epoch starts at `time` (still running).
    pub(crate) fn wrap(&self, time: f64) {
        let mut a = self.lock();
        a.time = time;
        a.at = Instant::now();
        a.epoch += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_runs_scaled_and_follows_audio_only_on_drift() {
        let c = MediaClock::new(2.0);
        assert_eq!(c.now().time, 0.0);
        c.set(1.0, true);
        std::thread::sleep(Duration::from_millis(30));
        let t = c.now().time;
        assert!(t > 1.05 && t < 1.5, "{t}");
        // Small differences are smoothed over, large ones re-anchor.
        assert!(!c.follow(c.now().time + 0.005, true));
        assert!(c.follow(5.0, true));
        assert!((c.now().time - 5.0).abs() < 0.01);
        assert!(c.set_running(false));
        let stopped = c.now().time;
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(c.now().time, stopped);
        assert_eq!(c.now().until(stopped + 1.0), None);
        let e = c.seek(3.0);
        assert_eq!((c.now().time, c.now().epoch), (3.0, e));
        c.wrap(0.0);
        assert_eq!(c.epoch(), e + 1);
        c.set_rate(1.0);
        c.set(0.0, true);
        let wait = c.now().until(0.5).unwrap();
        assert!(wait <= Duration::from_millis(500), "{wait:?}");
    }
}
