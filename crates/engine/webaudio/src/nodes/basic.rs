//! The simple nodes: destination, gain, constant source, stereo panner,
//! channel splitter and merger, delay and wave shaper.

use std::any::Any;
use std::f64::consts::FRAC_PI_2;
use std::sync::Arc;

use super::sources::Schedule;
use crate::QUANTUM;
use crate::graph::{ProcessCx, Processor};
use crate::mix::Bus;

/// `AudioDestinationNode`: its output is the context's output.
#[derive(Debug, Default)]
pub(crate) struct Destination;

impl Processor for Destination {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        cx.outputs[0].copy_from(&cx.inputs[0]);
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// Audio from outside the graph, one render quantum at a time (on the
/// render thread).
pub trait External: Send {
    /// Fills `out` with the next quantum (resizing it to the channels
    /// produced); returns `false` for silence.
    fn render(&mut self, out: &mut Vec<[f32; QUANTUM]>) -> bool;
}

/// A node whose output comes from an [`External`].
#[derive(Default)]
pub(crate) struct ExternalSource {
    pub source: Option<Box<dyn External>>,
    buf: Vec<[f32; QUANTUM]>,
}

impl std::fmt::Debug for ExternalSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalSource")
            .field("attached", &self.source.is_some())
            .finish()
    }
}

impl Processor for ExternalSource {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let out = &mut cx.outputs[0];
        let Some(src) = self.source.as_mut() else {
            out.make_silent();
            return false;
        };
        if !src.render(&mut self.buf) || self.buf.is_empty() {
            out.make_silent();
            return true;
        }
        out.reset(self.buf.len());
        out.silent = false;
        for (o, b) in out.ch.iter_mut().zip(&self.buf) {
            o.copy_from_slice(b);
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// Takes a node's input out of the graph, one render quantum at a time
/// (on the render thread): `MediaStreamAudioDestinationNode`'s track.
pub trait Tap: Send {
    /// Takes the next quantum of the input (`silent`: all zeros); returns
    /// `false` once the receiving end is gone (the tap is dropped).
    fn write(&mut self, input: &[[f32; QUANTUM]], silent: bool) -> bool;
}

/// `MediaStreamAudioDestinationNode`: its input goes to its taps (each
/// consumer of its stream's track has one).
#[derive(Default)]
pub(crate) struct StreamSink {
    pub taps: Vec<Box<dyn Tap>>,
}

impl std::fmt::Debug for StreamSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamSink")
            .field("taps", &self.taps.len())
            .finish()
    }
}

impl Processor for StreamSink {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        self.taps.retain_mut(|t| t.write(&input.ch, input.silent));
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `GainNode`.
#[derive(Debug, Default)]
pub(crate) struct Gain;

impl Processor for Gain {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        let out = &mut cx.outputs[0];
        if input.silent {
            out.make_silent();
            return false;
        }
        out.copy_from(input);
        let g = cx.params[0];
        if g.len == 1 {
            let v = g.values[0];
            if v != 1.0 {
                for c in &mut out.ch {
                    for s in c.iter_mut() {
                        *s *= v;
                    }
                }
            }
        } else {
            for c in &mut out.ch {
                for (s, v) in c.iter_mut().zip(g.values.iter()) {
                    *s *= v;
                }
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `ConstantSourceNode`.
#[derive(Debug, Default)]
pub(crate) struct Constant {
    pub schedule: Schedule,
}

impl Processor for Constant {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let Some((a, b)) = self.schedule.window(cx) else {
            cx.outputs[0].make_silent();
            return self.schedule.pending();
        };
        let p = cx.params[0];
        let out = &mut cx.outputs[0];
        out.reset(1);
        out.silent = false;
        for i in a..b {
            out.ch[0][i] = p.at(i);
        }
        self.schedule.pending()
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `StereoPannerNode` (equal-power, §1.31.3).
#[derive(Debug, Default)]
pub(crate) struct StereoPanner;

impl Processor for StereoPanner {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        let out = &mut cx.outputs[0];
        if input.silent {
            out.make_silent();
            return false;
        }
        out.reset(2);
        out.silent = false;
        let pan = cx.params[0];
        let stereo = input.channels() >= 2;
        // Gains in f64: cos(pi/2) must come out as (practically) zero.
        for i in 0..QUANTUM {
            let p = f64::from(pan.at(i).clamp(-1.0, 1.0));
            if !stereo {
                let x = (p + 1.0) / 2.0;
                let s = f64::from(input.ch[0][i]);
                out.ch[0][i] = (s * (x * FRAC_PI_2).cos()) as f32;
                out.ch[1][i] = (s * (x * FRAC_PI_2).sin()) as f32;
            } else {
                let (l, r) = (f64::from(input.ch[0][i]), f64::from(input.ch[1][i]));
                if p <= 0.0 {
                    let x = p + 1.0;
                    out.ch[0][i] = (l + r * (x * FRAC_PI_2).cos()) as f32;
                    out.ch[1][i] = (r * (x * FRAC_PI_2).sin()) as f32;
                } else {
                    let x = p;
                    out.ch[0][i] = (l * (x * FRAC_PI_2).cos()) as f32;
                    out.ch[1][i] = (r + l * (x * FRAC_PI_2).sin()) as f32;
                }
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `ChannelSplitterNode`: output `i` is input channel `i`.
#[derive(Debug, Default)]
pub(crate) struct Splitter;

impl Processor for Splitter {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        for (i, out) in cx.outputs.iter_mut().enumerate() {
            match input.ch.get(i) {
                Some(c) if !input.silent => {
                    out.reset(1);
                    out.silent = false;
                    out.ch[0] = *c;
                }
                _ => out.make_silent(),
            }
        }
        !input.silent
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `ChannelMergerNode`: input `i` (mono) becomes channel `i`.
#[derive(Debug, Default)]
pub(crate) struct Merger;

impl Processor for Merger {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let n = cx.inputs.len();
        let out = &mut cx.outputs[0];
        if cx.inputs.iter().all(|b| b.silent) {
            out.make_silent();
            return false;
        }
        out.reset(n);
        out.silent = false;
        for (i, input) in cx.inputs.iter().enumerate() {
            if !input.silent {
                out.ch[i] = input.ch[0];
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `DelayNode`: a ring per channel, linear interpolation.
#[derive(Debug)]
pub(crate) struct Delay {
    max_frames: usize,
    ring: Vec<Vec<f32>>,
    /// Frames written so far.
    written: u64,
    /// Frames of tail left after the input went silent.
    tail: usize,
    in_cycle: bool,
}

impl Delay {
    pub(crate) fn new(max_seconds: f64, sample_rate: f32) -> Delay {
        let max_frames = (max_seconds * f64::from(sample_rate)).ceil() as usize;
        Delay {
            max_frames,
            ring: Vec::new(),
            written: 0,
            tail: 0,
            in_cycle: false,
        }
    }

    fn len(&self) -> usize {
        self.max_frames + 2 * QUANTUM + 2
    }

    fn write(&mut self, input: &Bus) {
        let len = self.len();
        let n = if input.silent {
            self.ring.len()
        } else {
            input.channels().max(self.ring.len())
        };
        while self.ring.len() < n {
            self.ring.push(vec![0.0; len]);
        }
        for (c, ring) in self.ring.iter_mut().enumerate() {
            for i in 0..QUANTUM {
                let at = ((self.written + i as u64) % len as u64) as usize;
                ring[at] = if input.silent {
                    0.0
                } else {
                    input.ch.get(c).map_or(0.0, |b| b[i])
                };
            }
        }
        self.written += QUANTUM as u64;
        if input.silent {
            self.tail = self.tail.saturating_sub(QUANTUM);
        } else {
            self.tail = self.max_frames + QUANTUM;
        }
    }

    /// Reads the quantum ending `QUANTUM` frames after `base` (the first
    /// frame of this quantum in written-frame units).
    fn read(&self, cx: &mut ProcessCx<'_>, base: u64) {
        let out = &mut cx.outputs[0];
        if self.ring.is_empty() || (self.tail == 0 && !self.in_cycle) {
            out.make_silent();
            return;
        }
        let len = self.len() as f64;
        let sr = f64::from(cx.sample_rate);
        let min = if self.in_cycle { QUANTUM as f64 } else { 0.0 };
        let d = cx.params[0];
        out.reset(self.ring.len());
        out.silent = false;
        for i in 0..QUANTUM {
            let delay = (f64::from(d.at(i)) * sr).clamp(min, self.max_frames as f64);
            // Before the first frame written the ring holds zeros.
            let p = ((base + i as u64) as f64 - delay).rem_euclid(len);
            let k = p.floor() as usize;
            let f = (p - p.floor()) as f32;
            let k1 = (k + 1) % self.len();
            for (c, ring) in self.ring.iter().enumerate() {
                out.ch[c][i] = ring[k] + (ring[k1] - ring[k]) * f;
            }
        }
    }
}

impl Processor for Delay {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let base = self.written;
        let input = cx.inputs[0].clone();
        self.write(&input);
        if !self.in_cycle {
            self.read(cx, base);
        }
        self.tail > 0 || !input.silent
    }
    fn read_phase(&mut self, cx: &mut ProcessCx<'_>) {
        let base = self.written;
        self.read(cx, base);
    }
    fn is_delay(&self) -> bool {
        true
    }
    fn set_in_cycle(&mut self, in_cycle: bool) {
        self.in_cycle = in_cycle;
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `WaveShaperNode` oversampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Oversample {
    /// `none`.
    None,
    /// `2x`.
    X2,
    /// `4x`.
    X4,
}

/// Half-band low-pass FIR (windowed sinc, 2x) for oversampling.
const HALF_BAND: usize = 23;

fn half_band_taps() -> [f32; HALF_BAND] {
    let mut taps = [0f32; HALF_BAND];
    let m = (HALF_BAND - 1) as f64 / 2.0;
    let mut sum = 0.0;
    for (i, t) in taps.iter_mut().enumerate() {
        let x = i as f64 - m;
        let sinc = if x == 0.0 {
            0.5
        } else {
            (std::f64::consts::PI * x / 2.0).sin() / (std::f64::consts::PI * x)
        };
        let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (HALF_BAND - 1) as f64).cos()
            + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / (HALF_BAND - 1) as f64).cos();
        *t = (sinc * w) as f32;
        sum += sinc * w;
    }
    for t in &mut taps {
        *t /= sum as f32;
    }
    taps
}

/// A 2x up- or down-sampling stage with its filter history.
#[derive(Debug, Clone)]
struct Stage {
    up_hist: Vec<f32>,
    down_hist: Vec<f32>,
}

impl Stage {
    fn new() -> Stage {
        Stage {
            up_hist: vec![0.0; HALF_BAND],
            down_hist: vec![0.0; HALF_BAND],
        }
    }

    fn filter(hist: &mut [f32], taps: &[f32], x: f32) -> f32 {
        hist.rotate_right(1);
        hist[0] = x;
        hist.iter().zip(taps).map(|(h, t)| h * t).sum()
    }

    fn up(&mut self, taps: &[f32], input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        for &x in input {
            out.push(2.0 * Self::filter(&mut self.up_hist, taps, x));
            out.push(2.0 * Self::filter(&mut self.up_hist, taps, 0.0));
        }
    }

    fn down(&mut self, taps: &[f32], input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        for pair in input.chunks(2) {
            let y = Self::filter(&mut self.down_hist, taps, pair[0]);
            if let Some(&x1) = pair.get(1) {
                Self::filter(&mut self.down_hist, taps, x1);
            }
            out.push(y);
        }
    }
}

/// `WaveShaperNode`.
#[derive(Debug)]
pub(crate) struct WaveShaper {
    pub curve: Option<Arc<[f32]>>,
    pub oversample: Oversample,
    stages: Vec<[Stage; 2]>,
    taps: [f32; HALF_BAND],
    tail: usize,
}

impl Default for WaveShaper {
    fn default() -> Self {
        WaveShaper {
            curve: None,
            oversample: Oversample::None,
            stages: Vec::new(),
            taps: half_band_taps(),
            tail: 0,
        }
    }
}

/// The spec's curve mapping (§1.33).
pub(crate) fn shape(curve: &[f32], x: f32) -> f32 {
    let n = curve.len();
    if n == 0 {
        return x;
    }
    if n == 1 {
        return curve[0];
    }
    let v = (n - 1) as f32 / 2.0 * (x + 1.0);
    if v.is_nan() {
        return curve[(n - 1) / 2];
    }
    if v <= 0.0 {
        curve[0]
    } else if v >= (n - 1) as f32 {
        curve[n - 1]
    } else {
        let k = v.floor() as usize;
        let f = v - k as f32;
        (1.0 - f) * curve[k] + f * curve[k + 1]
    }
}

impl Processor for WaveShaper {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        let out = &mut cx.outputs[0];
        let Some(curve) = self.curve.clone() else {
            out.copy_from(input);
            return !input.silent;
        };
        // A curve shapes silence too (its value at 0 can be non-zero).
        let active = if input.silent {
            self.tail = self.tail.saturating_sub(QUANTUM);
            self.tail > 0
        } else {
            self.tail = 2 * HALF_BAND;
            true
        };
        let n = input.channels();
        out.reset(n);
        out.silent = false;
        if self.oversample == Oversample::None {
            for c in 0..n {
                for i in 0..QUANTUM {
                    let x = if input.silent { 0.0 } else { input.ch[c][i] };
                    out.ch[c][i] = shape(&curve, x);
                }
            }
            return active;
        }
        while self.stages.len() < n {
            self.stages.push([Stage::new(), Stage::new()]);
        }
        let (mut a, mut b) = (
            Vec::with_capacity(4 * QUANTUM),
            Vec::with_capacity(4 * QUANTUM),
        );
        for c in 0..n {
            let x: Vec<f32> = if input.silent {
                vec![0.0; QUANTUM]
            } else {
                input.ch[c].to_vec()
            };
            let st = &mut self.stages[c];
            st[0].up(&self.taps, &x, &mut a);
            if self.oversample == Oversample::X4 {
                st[1].up(&self.taps, &a, &mut b);
                for v in &mut b {
                    *v = shape(&curve, *v);
                }
                st[1].down(&self.taps, &b, &mut a);
            } else {
                for v in &mut a {
                    *v = shape(&curve, *v);
                }
            }
            st[0].down(&self.taps, &a, &mut b);
            out.ch[c].copy_from_slice(&b[..QUANTUM]);
        }
        active
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}
