//! AudioParam automation (Web Audio §1.6): the event list, its insertion
//! and cancellation rules, and the value of the timeline at any time,
//! with the spec's formulas evaluated at sample times `frame / rate`.
//!
//! Events take effect at the first sample frame at or after their time
//! (`ceil(t · rate)`). Old events are folded into an explicit start
//! point of the event after them, so a page that sets a value every
//! frame does not grow the list.

use std::sync::Arc;

use crate::QUANTUM;

/// a-rate (per sample) or k-rate (per render quantum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    /// One value per sample frame.
    A,
    /// One value per render quantum.
    K,
}

/// Why an automation call is refused (the bindings map it to a
/// `DOMException` or `RangeError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamError {
    /// `NotSupportedError`: overlaps a value curve.
    Overlap,
    /// `RangeError`: a bad argument.
    Range,
}

#[derive(Debug, Clone)]
enum Kind {
    Set,
    Linear,
    Exp,
    /// Exponential approach to `value` with this time constant.
    Target(f64),
    /// A value curve of this duration.
    Curve(Arc<[f32]>, f64),
}

#[derive(Debug, Clone)]
struct Event {
    kind: Kind,
    /// Event time (a ramp's end time).
    time: f64,
    value: f32,
    /// Where a ramp starts (time, value) or a target's starting value,
    /// when fixed at insertion or by folding older events.
    start: Option<(f64, f32)>,
}

impl Event {
    fn is_ramp(&self) -> bool {
        matches!(self.kind, Kind::Linear | Kind::Exp)
    }

    /// The (time, value) at which this event has fully taken effect, for
    /// the event after it; `None` for a target (it never ends).
    fn end(&self) -> Option<(f64, f32)> {
        match &self.kind {
            Kind::Set | Kind::Linear | Kind::Exp => Some((self.time, self.value)),
            Kind::Curve(c, d) => Some((self.time + d, *c.last().unwrap_or(&0.0))),
            Kind::Target(_) => None,
        }
    }
}

/// One AudioParam's automation state.
#[derive(Debug, Clone)]
pub struct Timeline {
    events: Vec<Event>,
    /// The value before any event (the default, then whatever setting
    /// `value` without events made it).
    intrinsic: f32,
}

fn curve_at(c: &[f32], start: f64, duration: f64, t: f64) -> f32 {
    let n = c.len();
    if n == 0 {
        return 0.0;
    }
    if t >= start + duration || n == 1 {
        return c[n - 1];
    }
    let v = (n - 1) as f64 / duration * (t - start);
    let k = v.floor().max(0.0) as usize;
    if k + 1 >= n {
        return c[n - 1];
    }
    let f = v - k as f64;
    (f64::from(c[k]) + (f64::from(c[k + 1]) - f64::from(c[k])) * f) as f32
}

fn linear(t0: f64, v0: f32, t1: f64, v1: f32, t: f64) -> f32 {
    if t1 <= t0 {
        return v1;
    }
    (f64::from(v0) + (f64::from(v1) - f64::from(v0)) * (t - t0) / (t1 - t0)) as f32
}

fn exponential(t0: f64, v0: f32, t1: f64, v1: f32, t: f64) -> f32 {
    if t1 <= t0 {
        return v1;
    }
    // Opposite signs or a zero start: hold until the end (spec).
    if v0 == 0.0 || (v0 < 0.0) != (v1 < 0.0) {
        return v0;
    }
    let r = f64::from(v1) / f64::from(v0);
    (f64::from(v0) * r.powf((t - t0) / (t1 - t0))) as f32
}

fn target(t0: f64, v0: f32, target: f32, tau: f64, t: f64) -> f32 {
    if tau <= 0.0 {
        return target;
    }
    (f64::from(target) + (f64::from(v0) - f64::from(target)) * (-(t - t0) / tau).exp()) as f32
}

impl Timeline {
    /// A timeline with no events.
    pub fn new(value: f32) -> Timeline {
        Timeline {
            events: Vec::new(),
            intrinsic: value,
        }
    }

    /// Whether events are scheduled.
    pub fn has_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// The value before any event.
    pub fn intrinsic(&self) -> f32 {
        self.intrinsic
    }

    /// Sets the value before any event (setting `value` with no events).
    pub fn set_intrinsic(&mut self, v: f32) {
        self.intrinsic = v;
    }

    /// The (time, value) the event at `i` starts from: what the events
    /// before it ended at.
    fn start_of(&self, i: usize) -> (f64, f32) {
        if let Some(s) = self.events[i].start {
            return s;
        }
        if i == 0 {
            return (self.events[0].time, self.intrinsic);
        }
        let prev = &self.events[i - 1];
        match prev.end() {
            Some(e) => e,
            // A ramp after a target that had not started when the ramp
            // was added: the ramp replaces the target (spec).
            None => {
                let (_, v) = self.start_of(i - 1);
                (prev.time, v)
            }
        }
    }

    /// The value at time `t`.
    pub fn value_at(&self, t: f64) -> f32 {
        // The first event after `t` (a ramp in progress counts as after).
        let next = self.events.partition_point(|e| e.time <= t);
        if let Some(e) = self.events.get(next)
            && e.is_ramp()
        {
            let (t0, v0) = self.start_of(next);
            if t >= t0 || next == 0 {
                return match e.kind {
                    Kind::Linear => linear(t0, v0, e.time, e.value, t.max(t0)),
                    _ => exponential(t0, v0, e.time, e.value, t.max(t0)),
                };
            }
        }
        if next == 0 {
            return self.intrinsic;
        }
        let i = next - 1;
        let e = &self.events[i];
        match &e.kind {
            Kind::Set | Kind::Linear | Kind::Exp => e.value,
            Kind::Target(tau) => {
                let v0 = match e.start {
                    Some((_, v)) => v,
                    None => self.value_before(i),
                };
                target(e.time, v0, e.value, *tau, t)
            }
            Kind::Curve(c, d) => curve_at(c, e.time, *d, t),
        }
    }

    /// The value just before event `i` takes effect.
    fn value_before(&self, i: usize) -> f32 {
        if i == 0 {
            return self.intrinsic;
        }
        let prev = &self.events[i - 1];
        match prev.end() {
            Some((_, v)) => v,
            None => {
                // Evaluate the earlier target at this event's time.
                let mut copy = self.clone();
                copy.events.truncate(i);
                copy.value_at(self.events[i].time)
            }
        }
    }

    /// The index of the curve whose span `[T, T+D)` contains `t`.
    fn curve_containing(&self, t: f64) -> Option<usize> {
        self.events.iter().position(|e| match &e.kind {
            Kind::Curve(_, d) => t >= e.time && t < e.time + d,
            _ => false,
        })
    }

    fn insert(&mut self, e: Event) -> Result<(), ParamError> {
        if self.curve_containing(e.time).is_some() {
            return Err(ParamError::Overlap);
        }
        let at = self.events.partition_point(|x| x.time <= e.time);
        self.events.insert(at, e);
        Ok(())
    }

    /// `setValueAtTime`.
    pub fn set_value_at(&mut self, value: f32, time: f64) -> Result<(), ParamError> {
        self.insert(Event {
            kind: Kind::Set,
            time,
            value,
            start: None,
        })
    }

    /// `linearRampToValueAtTime` (`exp`: the exponential one). `now` is
    /// the context's current time (a ramp without a previous event starts
    /// there, at the current value).
    pub fn ramp_to(
        &mut self,
        value: f32,
        time: f64,
        exp: bool,
        now: f64,
    ) -> Result<(), ParamError> {
        if self.curve_containing(time).is_some() {
            return Err(ParamError::Overlap);
        }
        let at = self.events.partition_point(|x| x.time <= time);
        let start = if at == 0 {
            Some((now.min(time), self.value_at(now)))
        } else {
            match &self.events[at - 1].kind {
                // A target that already started: the ramp starts now from
                // its current value.
                Kind::Target(_) if self.events[at - 1].time <= now => {
                    Some((now, self.value_at(now)))
                }
                _ => None,
            }
        };
        self.events.insert(
            at,
            Event {
                kind: if exp { Kind::Exp } else { Kind::Linear },
                time,
                value,
                start,
            },
        );
        Ok(())
    }

    /// `setTargetAtTime`.
    pub fn set_target_at(&mut self, target: f32, time: f64, tau: f64) -> Result<(), ParamError> {
        if tau == 0.0 {
            return self.set_value_at(target, time);
        }
        self.insert(Event {
            kind: Kind::Target(tau),
            time,
            value: target,
            start: None,
        })
    }

    /// `setValueCurveAtTime`.
    pub fn set_curve_at(
        &mut self,
        values: Arc<[f32]>,
        time: f64,
        duration: f64,
    ) -> Result<(), ParamError> {
        if values.len() < 2 || duration.is_nan() || duration <= 0.0 {
            return Err(ParamError::Range);
        }
        let end = time + duration;
        if self.events.iter().any(|e| e.time > time && e.time < end)
            || self.curve_containing(time).is_some()
        {
            return Err(ParamError::Overlap);
        }
        let last = *values.last().unwrap_or(&0.0);
        self.insert(Event {
            kind: Kind::Curve(values, duration),
            time,
            value: last,
            start: None,
        })
    }

    /// `cancelScheduledValues`.
    pub fn cancel(&mut self, time: f64) {
        self.events.retain(|e| {
            e.time < time && !matches!(&e.kind, Kind::Curve(_, d) if e.time + d > time)
        });
    }

    /// `cancelAndHoldAtTime`.
    pub fn cancel_and_hold(&mut self, time: f64) {
        let hold = self.value_at(time);
        let next = self.events.partition_point(|e| e.time <= time);
        let ramp = self
            .events
            .get(next)
            .filter(|e| e.is_ramp())
            .map(|e| (e.kind.clone(), self.start_of(next)));
        // A curve in progress at `time` ends there.
        let curve = self.curve_containing(time);
        self.events.truncate(next);
        if let Some(i) = curve
            && let Kind::Curve(c, _) = &self.events[i].kind
        {
            let (c, start) = (c.clone(), self.events[i].time);
            self.events[i].kind = Kind::Curve(c, (time - start).max(f64::MIN_POSITIVE));
            self.events[i].value = hold;
        }
        match ramp {
            Some((kind, start)) => self.events.push(Event {
                kind,
                time,
                value: hold,
                start: Some(start),
            }),
            None => {
                let target_running = self
                    .events
                    .last()
                    .is_some_and(|e| matches!(e.kind, Kind::Target(_)));
                if target_running || curve.is_some() {
                    self.events.push(Event {
                        kind: Kind::Set,
                        time,
                        value: hold,
                        start: None,
                    });
                }
            }
        }
    }

    /// Drops events that ended before `t` (folding them into the start of
    /// the event after them).
    pub fn prune(&mut self, t: f64) {
        while self.events.len() >= 2 && self.events[1].time <= t {
            // Event 1 has begun; what it needs from event 0 is fixed now.
            let start1 = self.start_of(1);
            let v0 = self.value_before(1);
            let e1 = &mut self.events[1];
            if e1.start.is_none() {
                e1.start = match e1.kind {
                    Kind::Linear | Kind::Exp => Some(start1),
                    Kind::Target(_) => Some((e1.time, v0)),
                    _ => None,
                };
            }
            if let Some((_, v)) = self.events[0].end() {
                self.intrinsic = v;
            }
            self.events.remove(0);
        }
    }

    /// Whether the value can change during `[t0, t1)`.
    pub fn varies_in(&self, t0: f64, t1: f64) -> bool {
        let next = self.events.partition_point(|e| e.time <= t0);
        if next < self.events.len() && self.events[next].time < t1 {
            return true;
        }
        if let Some(e) = self.events.get(next)
            && e.is_ramp()
        {
            return true;
        }
        if next == 0 {
            return false;
        }
        match &self.events[next - 1].kind {
            Kind::Target(_) => true,
            Kind::Curve(_, d) => self.events[next - 1].time + d > t0,
            _ => false,
        }
    }
}

/// An AudioParam as rendered: its timeline, range and rate.
#[derive(Debug, Clone)]
pub struct Param {
    /// The automation.
    pub timeline: Timeline,
    /// `defaultValue`.
    pub default: f32,
    /// `minValue`.
    pub min: f32,
    /// `maxValue`.
    pub max: f32,
    /// `automationRate`.
    pub rate: Rate,
    /// The rate cannot be changed (`InvalidStateError`).
    pub fixed_rate: bool,
    /// `[[current value]]`: the first sample of the last quantum (or what
    /// the `value` setter stored).
    pub current: f32,
    /// This quantum's computed values (`values[..len]`; len 1 when
    /// constant).
    pub values: Box<[f32; QUANTUM]>,
    /// How many of `values` are meaningful (1 or [`QUANTUM`]).
    pub len: usize,
}

impl Param {
    /// A param with this default and nominal range.
    pub fn new(default: f32, min: f32, max: f32, rate: Rate) -> Param {
        Param {
            timeline: Timeline::new(default),
            default,
            min,
            max,
            rate,
            fixed_rate: false,
            current: default,
            values: Box::new([default; QUANTUM]),
            len: 1,
        }
    }

    /// Computes the intrinsic values of the quantum starting at `frame`
    /// (without audio inputs; they are added by the graph).
    pub fn compute(&mut self, frame: u64, sample_rate: f64) {
        let t0 = frame as f64 / sample_rate;
        let t1 = (frame + QUANTUM as u64) as f64 / sample_rate;
        let varies = self.timeline.varies_in(t0, t1);
        if self.rate == Rate::K || !varies {
            self.values[0] = self.timeline.value_at(t0);
            self.len = 1;
        } else {
            for i in 0..QUANTUM {
                let t = (frame + i as u64) as f64 / sample_rate;
                self.values[i] = self.timeline.value_at(t);
            }
            self.len = QUANTUM;
        }
        self.timeline.prune(t0);
    }

    /// Clamps the computed values to the nominal range and stores the
    /// first one as the current value.
    pub fn finish(&mut self) {
        let (lo, hi) = (self.min, self.max);
        for v in &mut self.values[..self.len] {
            *v = if v.is_nan() {
                self.default
            } else {
                v.clamp(lo, hi)
            };
        }
        self.current = self.values[0];
    }

    /// The value at sample `i` of this quantum.
    #[inline]
    pub fn at(&self, i: usize) -> f32 {
        if self.len == 1 {
            self.values[0]
        } else {
            self.values[i]
        }
    }
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn render(p: &mut Param, frames: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut f = 0u64;
        while out.len() < frames {
            p.compute(f, SR);
            p.finish();
            for i in 0..QUANTUM {
                out.push(p.at(i));
            }
            f += QUANTUM as u64;
        }
        out.truncate(frames);
        out
    }

    #[test]
    fn set_value_is_sample_accurate() {
        let mut p = Param::new(0.0, -10.0, 10.0, Rate::A);
        // 100.5 frames: takes effect at frame 101.
        p.timeline.set_value_at(1.0, 100.5 / SR).unwrap();
        let v = render(&mut p, 256);
        assert_eq!(v[100], 0.0);
        assert_eq!(v[101], 1.0);
    }

    #[test]
    fn ramps_follow_the_spec_formulas() {
        let mut p = Param::new(0.0, -10.0, 10.0, Rate::A);
        p.timeline.set_value_at(1.0, 0.0).unwrap();
        p.timeline.ramp_to(3.0, 1000.0 / SR, false, 0.0).unwrap();
        p.timeline.ramp_to(0.5, 2000.0 / SR, true, 0.0).unwrap();
        let v = render(&mut p, 2200);
        for k in 0..1000 {
            let want = 1.0 + 2.0 * k as f64 / 1000.0;
            assert!((f64::from(v[k]) - want).abs() < 1e-5, "linear {k}");
        }
        for k in 1000..2000 {
            let want = 3.0 * (0.5f64 / 3.0).powf((k - 1000) as f64 / 1000.0);
            assert!((f64::from(v[k]) - want).abs() < 1e-5, "exp {k}");
        }
        assert_eq!(v[2100], 0.5);
    }

    #[test]
    fn target_and_curve() {
        let mut p = Param::new(1.0, -10.0, 10.0, Rate::A);
        p.timeline.set_target_at(0.0, 0.0, 0.01).unwrap();
        let v = render(&mut p, 500);
        for k in [0usize, 100, 480] {
            let want = (-(k as f64 / SR) / 0.01).exp();
            assert!((f64::from(v[k]) - want).abs() < 1e-6);
        }
        let mut p = Param::new(0.0, -10.0, 10.0, Rate::A);
        let curve: Arc<[f32]> = Arc::from(vec![0.0, 1.0, 0.0]);
        p.timeline.set_curve_at(curve, 0.0, 200.0 / SR).unwrap();
        let v = render(&mut p, 300);
        assert!((v[50] - 0.5).abs() < 1e-6);
        assert!((v[100] - 1.0).abs() < 1e-6);
        assert_eq!(v[250], 0.0);
    }

    #[test]
    fn curves_refuse_overlaps() {
        let mut t = Timeline::new(0.0);
        t.set_curve_at(Arc::from(vec![0.0, 1.0]), 1.0, 1.0).unwrap();
        assert_eq!(t.set_value_at(0.0, 1.5), Err(ParamError::Overlap));
        assert_eq!(t.set_value_at(0.0, 2.0), Ok(()));
        assert_eq!(
            t.set_curve_at(Arc::from(vec![0.0, 1.0]), 0.5, 1.0),
            Err(ParamError::Overlap)
        );
    }

    #[test]
    fn cancel_and_hold_truncates_a_ramp() {
        let mut t = Timeline::new(0.0);
        t.set_value_at(0.0, 0.0).unwrap();
        t.ramp_to(1.0, 1.0, false, 0.0).unwrap();
        t.cancel_and_hold(0.25);
        assert!((t.value_at(0.125) - 0.125).abs() < 1e-6);
        assert!((t.value_at(0.5) - 0.25).abs() < 1e-6);
        let mut t = Timeline::new(0.0);
        t.set_value_at(0.0, 0.0).unwrap();
        t.ramp_to(1.0, 1.0, false, 0.0).unwrap();
        t.cancel(0.5);
        assert_eq!(t.value_at(0.75), 0.0);
    }

    #[test]
    fn pruning_keeps_the_values() {
        let mut p = Param::new(0.0, -1000.0, 1000.0, Rate::A);
        for k in 0..100 {
            p.timeline
                .set_value_at(k as f32, (k * 64) as f64 / SR)
                .unwrap();
        }
        p.timeline.ramp_to(0.0, 8000.0 / SR, false, 0.0).unwrap();
        let v = render(&mut p, 8100);
        assert_eq!(v[64 * 50], 50.0);
        assert!(p.timeline.events.len() <= 2);
        let want = 99.0 * (1.0 - (7000.0 - 99.0 * 64.0) / (8000.0 - 99.0 * 64.0));
        assert!((f64::from(v[7000]) - want).abs() < 1e-3);
    }
}
