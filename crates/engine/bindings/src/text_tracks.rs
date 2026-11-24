//! "Time marches on" for text tracks
//! (<https://html.spec.whatwg.org/multipage/media.html#time-marches-on>):
//! which cues are active at the current playback position, and the
//! `enter` / `exit` events to fire, in order. The text track objects are
//! JavaScript (media.js); this is the part that is pure computation.

/// One cue of an enabled (hidden or showing) text track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarchCue {
    /// Start time, seconds.
    pub start: f64,
    /// End time, seconds.
    pub end: f64,
    /// The cue's active flag before this run.
    pub active: bool,
}

/// An `enter` or `exit` event for a cue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CueEvent {
    /// The time the event is for (sort key).
    pub time: f64,
    /// The cue's index in the input.
    pub cue: usize,
    /// `enter` (else `exit`).
    pub enter: bool,
}

/// The outcome of a run that changed something.
#[derive(Debug, Clone, PartialEq)]
pub struct March {
    /// Each cue's new active flag.
    pub active: Vec<bool>,
    /// The events, in firing order.
    pub events: Vec<CueEvent>,
}

/// Runs "time marches on" over `cues` (all cues of the element's hidden and
/// showing tracks, in track order and, within a track, in text track cue
/// order) for a move of the playback position from `last` to `now`;
/// `normal`: the move is ordinary playback (not a seek), so cues that
/// started and ended in between are "missed cues" that get both events.
/// `None` when no active flag changes and no cue was missed.
pub fn time_marches_on(cues: &[MarchCue], last: f64, now: f64, normal: bool) -> Option<March> {
    let current: Vec<bool> = cues.iter().map(|c| c.start <= now && c.end > now).collect();
    let forward = normal && now >= last;
    let missed: Vec<bool> = cues
        .iter()
        .zip(&current)
        .map(|(c, &cur)| forward && !cur && c.start >= last && c.end <= now)
        .collect();
    let unchanged = cues.iter().zip(&current).all(|(c, &cur)| c.active == cur);
    if unchanged && !missed.contains(&true) {
        return None;
    }
    let mut events = Vec::new();
    for (i, c) in cues.iter().enumerate() {
        if missed[i] {
            events.push(CueEvent {
                time: c.start,
                cue: i,
                enter: true,
            });
            events.push(CueEvent {
                time: c.end,
                cue: i,
                enter: false,
            });
        } else if current[i] && !c.active {
            events.push(CueEvent {
                time: c.start,
                cue: i,
                enter: true,
            });
        } else if !current[i] && c.active {
            events.push(CueEvent {
                time: c.end,
                cue: i,
                enter: false,
            });
        }
    }
    // By time, then cue order, then enter before exit.
    events.sort_by(|a, b| {
        a.time
            .total_cmp(&b.time)
            .then(a.cue.cmp(&b.cue))
            .then(b.enter.cmp(&a.enter))
    });
    Some(March {
        active: current,
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: f64, end: f64, active: bool) -> MarchCue {
        MarchCue { start, end, active }
    }

    fn ev(time: f64, cue: usize, enter: bool) -> CueEvent {
        CueEvent { time, cue, enter }
    }

    #[test]
    fn cues_become_active_and_inactive_with_time() {
        let cues = [cue(1.0, 3.0, false), cue(2.0, 4.0, false)];
        // Before any cue: nothing changes.
        assert_eq!(time_marches_on(&cues, 0.0, 0.5, true), None);
        // At 1.5 the first is active (start inclusive).
        let m = time_marches_on(&cues, 0.5, 1.0, true).unwrap();
        assert_eq!(m.active, [true, false]);
        assert_eq!(m.events, [ev(1.0, 0, true)]);
        // Both at 2.5; the first ends at 3 (end exclusive).
        let cues = [cue(1.0, 3.0, true), cue(2.0, 4.0, false)];
        let m = time_marches_on(&cues, 1.0, 2.5, true).unwrap();
        assert_eq!(m.active, [true, true]);
        assert_eq!(m.events, [ev(2.0, 1, true)]);
        let cues = [cue(1.0, 3.0, true), cue(2.0, 4.0, true)];
        let m = time_marches_on(&cues, 2.5, 3.0, true).unwrap();
        assert_eq!(m.active, [false, true]);
        assert_eq!(m.events, [ev(3.0, 0, false)]);
        // Nothing new while it stays the same.
        let cues = [cue(1.0, 3.0, false), cue(2.0, 4.0, true)];
        assert_eq!(time_marches_on(&cues, 3.0, 3.5, true), None);
    }

    #[test]
    fn missed_cues_get_both_events_in_normal_playback_only() {
        let cues = [cue(1.0, 1.2, false), cue(1.5, 5.0, false)];
        let m = time_marches_on(&cues, 0.9, 1.6, true).unwrap();
        assert_eq!(m.active, [false, true]);
        assert_eq!(
            m.events,
            [ev(1.0, 0, true), ev(1.2, 0, false), ev(1.5, 1, true)]
        );
        // A seek over it misses nothing.
        let m = time_marches_on(&cues, 0.9, 1.6, false).unwrap();
        assert_eq!(m.events, [ev(1.5, 1, true)]);
        // Neither does going backwards (a loop).
        let m = time_marches_on(&cues, 6.0, 1.6, true).unwrap();
        assert_eq!(m.events, [ev(1.5, 1, true)]);
    }

    #[test]
    fn seeking_away_exits_and_ties_order_by_cue_then_enter_first() {
        // Seek from 2 (cue 0 active) to 7: cue 0 exits, cue 1 enters.
        let cues = [cue(1.0, 3.0, true), cue(6.0, 8.0, false)];
        let m = time_marches_on(&cues, 2.0, 7.0, false).unwrap();
        assert_eq!(m.active, [false, true]);
        assert_eq!(m.events, [ev(3.0, 0, false), ev(6.0, 1, true)]);
        // Same times: cue order, and enter before exit for one cue.
        let cues = [
            cue(2.0, 2.0, false),
            cue(2.0, 3.0, false),
            cue(0.0, 2.0, true),
        ];
        let m = time_marches_on(&cues, 1.9, 2.5, true).unwrap();
        assert_eq!(m.active, [false, true, false]);
        assert_eq!(
            m.events,
            [
                ev(2.0, 0, true),
                ev(2.0, 0, false),
                ev(2.0, 1, true),
                ev(2.0, 2, false)
            ]
        );
    }

    #[test]
    fn zero_length_and_reversed_cues_are_never_active() {
        let cues = [cue(2.0, 2.0, false), cue(3.0, 1.0, false)];
        assert_eq!(time_marches_on(&cues, 0.0, 2.0, false), None);
        assert_eq!(time_marches_on(&cues, 0.0, 2.5, false), None);
    }
}
