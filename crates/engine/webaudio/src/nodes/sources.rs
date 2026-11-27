//! Scheduled sources: `AudioBufferSourceNode` and `OscillatorNode` (the
//! constant source is in `basic`). Start and stop are sample accurate:
//! a source plays the frames whose time is in `[start, stop)`, and its
//! first frame is offset by the fraction between the start time and that
//! frame (sub-sample accurate start, §1.9.5).

use std::any::Any;
use std::sync::Arc;

use crate::graph::{ProcessCx, Processor};
use crate::periodic::{self, WaveTables};
use crate::{AudioData, Event, QUANTUM};

/// `start()`/`stop()` state.
#[derive(Debug, Default, Clone)]
pub(crate) struct Schedule {
    pub start: Option<f64>,
    pub stop: Option<f64>,
    pub ended: bool,
}

impl Schedule {
    /// Started and not ended (keeps the node alive).
    pub(crate) fn pending(&self) -> bool {
        self.start.is_some() && !self.ended
    }

    /// Marks the source ended and tells the control thread (once).
    pub(crate) fn end(&mut self, cx: &mut ProcessCx<'_>) {
        if !self.ended {
            self.ended = true;
            cx.events.push(Event::Ended(cx.node));
        }
    }

    /// The frames `[a, b)` of this quantum to play, ending the source when
    /// its stop time falls in this quantum.
    pub(crate) fn window(&mut self, cx: &mut ProcessCx<'_>) -> Option<(usize, usize)> {
        let start = self.start?;
        if self.ended {
            return None;
        }
        let sr = f64::from(cx.sample_rate);
        let f0 = cx.frame as f64;
        let first = (start * sr).ceil();
        let stop = self
            .stop
            .map_or(f64::INFINITY, |s| (s * sr).ceil().max(first));
        let a = (first - f0).clamp(0.0, QUANTUM as f64) as usize;
        let b = (stop - f0).clamp(0.0, QUANTUM as f64) as usize;
        if stop <= f0 + QUANTUM as f64 {
            self.end(cx);
        }
        (b > a).then_some((a, b))
    }

    /// The fraction of a frame between the start time and the first frame.
    pub(crate) fn sub_sample(&self, sr: f64) -> f64 {
        self.start.map_or(0.0, |s| (s * sr).ceil() - s * sr)
    }
}

/// `AudioBufferSourceNode` (§1.9).
#[derive(Debug, Default)]
pub(crate) struct BufferSource {
    pub schedule: Schedule,
    pub buffer: Option<Arc<AudioData>>,
    pub looping: bool,
    pub loop_start: f64,
    pub loop_end: f64,
    /// `start()`'s offset (seconds of buffer time).
    pub offset: f64,
    /// `start()`'s duration (seconds of buffer time).
    pub duration: Option<f64>,
    /// Playhead (buffer frames).
    pos: f64,
    playing: bool,
    /// Buffer time played (for `duration`).
    played: f64,
}

impl BufferSource {
    fn loop_bounds(&self, data: &AudioData) -> (f64, f64) {
        let dur = data.length() as f64 / f64::from(data.sample_rate);
        let (ls, le) = (self.loop_start, self.loop_end);
        if (ls != 0.0 || le != 0.0) && ls >= 0.0 && le > 0.0 && ls < le {
            (ls, le.min(dur))
        } else {
            (0.0, dur)
        }
    }
}

impl Processor for BufferSource {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let Some((a, b)) = self.schedule.window(cx) else {
            cx.outputs[0].make_silent();
            return self.schedule.pending();
        };
        let Some(data) = self.buffer.clone() else {
            // Playing a null buffer: one channel of silence.
            cx.outputs[0].make_silent();
            return self.schedule.pending();
        };
        let sr = f64::from(cx.sample_rate);
        let bsr = f64::from(data.sample_rate);
        let len = data.length();
        let rate = f64::from(cx.param(0).at(0)) * 2f64.powf(f64::from(cx.param(1).at(0)) / 1200.0);
        let step = rate * bsr / sr;
        let channels = data.channels.len().max(1);
        let (ls, le) = self.loop_bounds(&data);
        let (ls, le) = (ls * bsr, le * bsr);
        let out = &mut cx.outputs[0];
        out.reset(channels);
        out.silent = false;
        let mut end_at = None;
        for i in a..b {
            if !self.playing {
                self.playing = true;
                let offset = self.offset.clamp(0.0, len as f64 / bsr);
                let sub = self.schedule.sub_sample(sr);
                self.pos = offset * bsr + sub * step;
                // The duration counts from the start time, not the first frame.
                self.played = sub * step.abs();
                if self.looping && self.pos >= le && le > ls {
                    // An offset past the loop end wraps into the loop.
                    self.pos = ls + (self.pos - ls) % (le - ls);
                }
            }
            if let Some(d) = self.duration
                && self.played >= d * bsr - 1e-9
            {
                end_at = Some(i);
                break;
            }
            if self.looping && le > ls {
                if step >= 0.0 && self.pos >= le {
                    self.pos = ls + (self.pos - ls) % (le - ls);
                } else if step < 0.0 && self.pos < ls {
                    self.pos = le - (ls - self.pos) % (le - ls);
                }
            } else if self.pos >= len as f64 || self.pos < 0.0 {
                end_at = Some(i);
                break;
            }
            let k = self.pos.floor();
            let f = (self.pos - k) as f32;
            let k = k as usize;
            let next = if k + 1 < len {
                Some(k + 1)
            } else if self.looping && le > ls {
                Some(ls as usize)
            } else {
                None
            };
            for (c, ch) in data.channels.iter().enumerate() {
                let s0 = ch.get(k).copied().unwrap_or(0.0);
                let v = match next {
                    Some(n) if f != 0.0 => s0 + (ch.get(n).copied().unwrap_or(0.0) - s0) * f,
                    _ => s0,
                };
                out.ch[c][i] = v;
            }
            self.pos += step;
            self.played += step.abs();
        }
        if end_at.is_some() {
            self.schedule.end(cx);
        }
        self.schedule.pending()
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `OscillatorType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscType {
    /// `sine`.
    Sine,
    /// `square`.
    Square,
    /// `sawtooth`.
    Sawtooth,
    /// `triangle`.
    Triangle,
    /// `custom` (a `PeriodicWave`).
    Custom,
}

/// `OscillatorNode` (§1.26).
#[derive(Debug)]
pub(crate) struct Oscillator {
    pub schedule: Schedule,
    pub kind: OscType,
    pub tables: Option<Arc<WaveTables>>,
    /// Phase in periods.
    phase: f64,
    playing: bool,
}

impl Oscillator {
    pub(crate) fn new(kind: OscType, tables: Option<Arc<WaveTables>>) -> Oscillator {
        let mut o = Oscillator {
            schedule: Schedule::default(),
            kind,
            tables: None,
            phase: 0.0,
            playing: false,
        };
        o.set_type(kind, tables);
        o
    }

    /// Changes the waveform (`tables` for `Custom`).
    pub(crate) fn set_type(&mut self, kind: OscType, tables: Option<Arc<WaveTables>>) {
        self.kind = kind;
        self.tables = match kind {
            OscType::Sine => None,
            OscType::Square => Some(periodic::builtin(periodic::Shape::Square)),
            OscType::Sawtooth => Some(periodic::builtin(periodic::Shape::Sawtooth)),
            OscType::Triangle => Some(periodic::builtin(periodic::Shape::Triangle)),
            OscType::Custom => tables,
        };
    }
}

impl Processor for Oscillator {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let Some((a, b)) = self.schedule.window(cx) else {
            cx.outputs[0].make_silent();
            return self.schedule.pending();
        };
        let sr = f64::from(cx.sample_rate);
        let nyquist = cx.sample_rate / 2.0;
        let (freq, detune) = (cx.params[0], cx.params[1]);
        let out = &mut cx.outputs[0];
        out.reset(1);
        out.silent = false;
        let constant = freq.len == 1 && detune.len == 1;
        let f_const = freq.values[0] * 2f32.powf(detune.values[0] / 1200.0);
        let tables = self.tables.clone();
        let table_const = tables.as_deref().map(|t| t.table_for(f_const, nyquist));
        for i in a..b {
            let f = if constant {
                f_const
            } else {
                freq.at(i) * 2f32.powf(detune.at(i) / 1200.0)
            };
            // At or above the Nyquist frequency an oscillator is silent.
            let audible = f.is_finite() && f.abs() < nyquist;
            let f = if f.is_finite() {
                f.clamp(-nyquist, nyquist)
            } else {
                0.0
            };
            if !self.playing {
                self.playing = true;
                self.phase = self.schedule.sub_sample(sr) * f64::from(f) / sr;
            }
            let v = match (&tables, table_const) {
                (None, _) => (2.0 * std::f64::consts::PI * self.phase).sin() as f32,
                (Some(_), Some(t)) if constant => periodic::lookup(t, self.phase),
                (Some(t), _) => periodic::lookup(t.table_for(f, nyquist), self.phase),
            };
            out.ch[0][i] = if audible { v } else { 0.0 };
            self.phase += f64::from(f) / sr;
            self.phase -= self.phase.floor();
        }
        self.schedule.pending()
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}
