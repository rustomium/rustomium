//! `BiquadFilterNode` (§1.13, coefficients as in the Audio EQ Cookbook
//! with the spec's (and Chrome's) limits at 0 and Nyquist) and
//! `IIRFilterNode` (§1.21). Filters run in `f64`.

use std::any::Any;

use crate::QUANTUM;
use crate::graph::{ProcessCx, Processor};

/// `BiquadFilterType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiquadType {
    /// `lowpass`.
    Lowpass,
    /// `highpass`.
    Highpass,
    /// `bandpass`.
    Bandpass,
    /// `lowshelf`.
    Lowshelf,
    /// `highshelf`.
    Highshelf,
    /// `peaking`.
    Peaking,
    /// `notch`.
    Notch,
    /// `allpass`.
    Allpass,
}

/// Normalized coefficients (`a0` = 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coefficients {
    /// Feed-forward.
    pub b0: f64,
    /// Feed-forward.
    pub b1: f64,
    /// Feed-forward.
    pub b2: f64,
    /// Feedback.
    pub a1: f64,
    /// Feedback.
    pub a2: f64,
}

const WIRE: Coefficients = Coefficients {
    b0: 1.0,
    b1: 0.0,
    b2: 0.0,
    a1: 0.0,
    a2: 0.0,
};

fn gain_only(g: f64) -> Coefficients {
    Coefficients { b0: g, ..WIRE }
}

fn normalize(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Coefficients {
    let s = 1.0 / a0;
    Coefficients {
        b0: b0 * s,
        b1: b1 * s,
        b2: b2 * s,
        a1: a1 * s,
        a2: a2 * s,
    }
}

/// The coefficients for `kind` at `frequency` Hz (detune applied),
/// `q` and `gain` dB, at `sample_rate`.
pub fn coefficients(
    kind: BiquadType,
    sample_rate: f64,
    frequency: f64,
    detune: f64,
    q: f64,
    gain: f64,
) -> Coefficients {
    let nyquist = sample_rate / 2.0;
    let f0 = frequency * 2f64.powf(detune / 1200.0);
    let freq = (f0 / nyquist).clamp(0.0, 1.0);
    let freq = if freq.is_nan() { 0.0 } else { freq };
    let a = 10f64.powf(gain / 40.0);
    let pi = std::f64::consts::PI;
    match kind {
        BiquadType::Lowpass => {
            if freq == 1.0 {
                WIRE
            } else if freq == 0.0 {
                gain_only(0.0)
            } else {
                let theta = pi * freq;
                let alpha = theta.sin() / (2.0 * 10f64.powf(q / 20.0));
                let cosw = theta.cos();
                let beta = (1.0 - cosw) / 2.0;
                normalize(
                    beta,
                    2.0 * beta,
                    beta,
                    1.0 + alpha,
                    -2.0 * cosw,
                    1.0 - alpha,
                )
            }
        }
        BiquadType::Highpass => {
            if freq == 1.0 {
                gain_only(0.0)
            } else if freq == 0.0 {
                WIRE
            } else {
                let theta = pi * freq;
                let alpha = theta.sin() / (2.0 * 10f64.powf(q / 20.0));
                let cosw = theta.cos();
                let beta = (1.0 + cosw) / 2.0;
                normalize(
                    beta,
                    -2.0 * beta,
                    beta,
                    1.0 + alpha,
                    -2.0 * cosw,
                    1.0 - alpha,
                )
            }
        }
        BiquadType::Bandpass => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let w0 = pi * freq;
                    let alpha = w0.sin() / (2.0 * q);
                    let k = w0.cos();
                    normalize(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * k, 1.0 - alpha)
                } else {
                    WIRE
                }
            } else {
                gain_only(0.0)
            }
        }
        BiquadType::Lowshelf => {
            if freq == 1.0 {
                gain_only(a * a)
            } else if freq == 0.0 {
                WIRE
            } else {
                let w0 = pi * freq;
                // Shelf slope S = 1: sqrt((A + 1/A)(1/S - 1) + 2) = sqrt(2).
                let alpha = 0.5 * w0.sin() * std::f64::consts::SQRT_2;
                let k = w0.cos();
                let k2 = 2.0 * a.sqrt() * alpha;
                let (ap1, am1) = (a + 1.0, a - 1.0);
                normalize(
                    a * (ap1 - am1 * k + k2),
                    2.0 * a * (am1 - ap1 * k),
                    a * (ap1 - am1 * k - k2),
                    ap1 + am1 * k + k2,
                    -2.0 * (am1 + ap1 * k),
                    ap1 + am1 * k - k2,
                )
            }
        }
        BiquadType::Highshelf => {
            if freq == 1.0 {
                WIRE
            } else if freq > 0.0 {
                let w0 = pi * freq;
                // Shelf slope S = 1: sqrt((A + 1/A)(1/S - 1) + 2) = sqrt(2).
                let alpha = 0.5 * w0.sin() * std::f64::consts::SQRT_2;
                let k = w0.cos();
                let k2 = 2.0 * a.sqrt() * alpha;
                let (ap1, am1) = (a + 1.0, a - 1.0);
                normalize(
                    a * (ap1 + am1 * k + k2),
                    -2.0 * a * (am1 + ap1 * k),
                    a * (ap1 + am1 * k - k2),
                    ap1 - am1 * k + k2,
                    2.0 * (am1 - ap1 * k),
                    ap1 - am1 * k - k2,
                )
            } else {
                gain_only(a * a)
            }
        }
        BiquadType::Peaking => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let w0 = pi * freq;
                    let alpha = w0.sin() / (2.0 * q);
                    let k = w0.cos();
                    normalize(
                        1.0 + alpha * a,
                        -2.0 * k,
                        1.0 - alpha * a,
                        1.0 + alpha / a,
                        -2.0 * k,
                        1.0 - alpha / a,
                    )
                } else {
                    gain_only(a * a)
                }
            } else {
                WIRE
            }
        }
        BiquadType::Notch => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let w0 = pi * freq;
                    let alpha = w0.sin() / (2.0 * q);
                    let k = w0.cos();
                    normalize(1.0, -2.0 * k, 1.0, 1.0 + alpha, -2.0 * k, 1.0 - alpha)
                } else {
                    gain_only(0.0)
                }
            } else {
                WIRE
            }
        }
        BiquadType::Allpass => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let w0 = pi * freq;
                    let alpha = w0.sin() / (2.0 * q);
                    let k = w0.cos();
                    normalize(
                        1.0 - alpha,
                        -2.0 * k,
                        1.0 + alpha,
                        1.0 + alpha,
                        -2.0 * k,
                        1.0 - alpha,
                    )
                } else {
                    gain_only(-1.0)
                }
            } else {
                WIRE
            }
        }
    }
}

/// `|H|` and `arg H` of a rational transfer function at `freqs` Hz
/// (`NaN` outside `[0, nyquist]`).
pub fn frequency_response(
    b: &[f64],
    a: &[f64],
    sample_rate: f64,
    freqs: &[f32],
    mag: &mut [f32],
    phase: &mut [f32],
) {
    let nyquist = sample_rate / 2.0;
    for (i, &f) in freqs.iter().enumerate() {
        let f = f64::from(f);
        if !(0.0..=nyquist).contains(&f) {
            if let Some(m) = mag.get_mut(i) {
                *m = f32::NAN;
            }
            if let Some(p) = phase.get_mut(i) {
                *p = f32::NAN;
            }
            continue;
        }
        let w = std::f64::consts::PI * f / nyquist;
        // Evaluate Σ c_k z^-k at z = e^{jw}.
        let eval = |c: &[f64]| {
            let (mut re, mut im) = (0.0, 0.0);
            for (k, &v) in c.iter().enumerate() {
                let t = -w * k as f64;
                re += v * t.cos();
                im += v * t.sin();
            }
            (re, im)
        };
        let (nr, ni) = eval(b);
        let (dr, di) = eval(a);
        let d = dr * dr + di * di;
        let (hr, hi) = ((nr * dr + ni * di) / d, (ni * dr - nr * di) / d);
        if let Some(m) = mag.get_mut(i) {
            *m = (hr * hr + hi * hi).sqrt() as f32;
        }
        if let Some(p) = phase.get_mut(i) {
            *p = hi.atan2(hr) as f32;
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct State {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

/// `BiquadFilterNode`. Params: frequency, detune, Q, gain.
#[derive(Debug)]
pub(crate) struct Biquad {
    pub kind: BiquadType,
    state: Vec<State>,
    /// Quanta of silent input processed since the last signal.
    quiet: usize,
}

impl Biquad {
    pub(crate) fn new(kind: BiquadType) -> Biquad {
        Biquad {
            kind,
            state: Vec::new(),
            quiet: 0,
        }
    }
}

/// Quanta a filter keeps ringing after its input stops (then its output
/// is cut, once its state is negligible).
const MAX_RING: usize = 4096;

fn negligible(s: &[State]) -> bool {
    s.iter()
        .all(|s| s.y1.abs() < 1e-9 && s.y2.abs() < 1e-9 && s.x1 == 0.0 && s.x2 == 0.0)
}

impl Processor for Biquad {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        if input.silent {
            self.quiet += 1;
            if self.state.is_empty() || negligible(&self.state) || self.quiet > MAX_RING {
                self.state.iter_mut().for_each(|s| *s = State::default());
                cx.outputs[0].make_silent();
                return false;
            }
        } else {
            self.quiet = 0;
        }
        let n = if input.silent {
            self.state.len()
        } else {
            input.channels()
        };
        self.state.resize(n, State::default());
        let sr = f64::from(cx.sample_rate);
        let (f, d, q, g) = (cx.params[0], cx.params[1], cx.params[2], cx.params[3]);
        let varying = f.len > 1 || d.len > 1 || q.len > 1 || g.len > 1;
        let coef_at = |i: usize| {
            coefficients(
                self.kind,
                sr,
                f64::from(f.at(i)),
                f64::from(d.at(i)),
                f64::from(q.at(i)),
                f64::from(g.at(i)),
            )
        };
        let fixed = coef_at(0);
        let out = &mut cx.outputs[0];
        out.reset(n);
        out.silent = false;
        let coefs: Vec<Coefficients> = if varying {
            (0..QUANTUM).map(coef_at).collect()
        } else {
            Vec::new()
        };
        for c in 0..n {
            let s = &mut self.state[c];
            for i in 0..QUANTUM {
                let k = coefs.get(i).copied().unwrap_or(fixed);
                let x = if input.silent {
                    0.0
                } else {
                    f64::from(input.ch[c][i])
                };
                let y = k.b0 * x + k.b1 * s.x1 + k.b2 * s.x2 - k.a1 * s.y1 - k.a2 * s.y2;
                s.x2 = s.x1;
                s.x1 = x;
                s.y2 = s.y1;
                s.y1 = if y.abs() < 1e-300 { 0.0 } else { y };
                out.ch[c][i] = y as f32;
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

/// `IIRFilterNode`: feed-forward `b` and feedback `a` normalized by
/// `a[0]`.
#[derive(Debug)]
pub(crate) struct Iir {
    pub b: Vec<f64>,
    pub a: Vec<f64>,
    /// Per channel: past inputs and outputs (most recent first).
    hist: Vec<(Vec<f64>, Vec<f64>)>,
    quiet: usize,
}

impl Iir {
    pub(crate) fn new(feedforward: &[f64], feedback: &[f64]) -> Iir {
        let a0 = feedback.first().copied().unwrap_or(1.0);
        Iir {
            b: feedforward.iter().map(|v| v / a0).collect(),
            a: feedback.iter().map(|v| v / a0).collect(),
            hist: Vec::new(),
            quiet: 0,
        }
    }
}

impl Processor for Iir {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        if input.silent {
            self.quiet += 1;
            let quiet = self
                .hist
                .iter()
                .all(|(x, y)| x.iter().all(|v| *v == 0.0) && y.iter().all(|v| v.abs() < 1e-9));
            if self.hist.is_empty() || quiet || self.quiet > MAX_RING {
                self.hist.clear();
                cx.outputs[0].make_silent();
                return false;
            }
        } else {
            self.quiet = 0;
        }
        let n = if input.silent {
            self.hist.len()
        } else {
            input.channels()
        };
        let (nb, na) = (self.b.len(), self.a.len());
        self.hist
            .resize(n, (vec![0.0; nb.max(1)], vec![0.0; na.max(1)]));
        let out = &mut cx.outputs[0];
        out.reset(n);
        out.silent = false;
        for c in 0..n {
            let (xs, ys) = &mut self.hist[c];
            for i in 0..QUANTUM {
                let x = if input.silent {
                    0.0
                } else {
                    f64::from(input.ch[c][i])
                };
                xs.rotate_right(1);
                xs[0] = x;
                let mut y = 0.0;
                for (k, b) in self.b.iter().enumerate() {
                    y += b * xs[k];
                }
                for k in 1..na {
                    y -= self.a[k] * ys[k - 1];
                }
                ys.rotate_right(1);
                ys[0] = if y.abs() < 1e-300 { 0.0 } else { y };
                out.ch[c][i] = y as f32;
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowpass_response_at_dc_and_nyquist() {
        let c = coefficients(BiquadType::Lowpass, 48_000.0, 1000.0, 0.0, 0.0, 0.0);
        let (mut m, mut p) = ([0f32; 3], [0f32; 3]);
        frequency_response(
            &[c.b0, c.b1, c.b2],
            &[1.0, c.a1, c.a2],
            48_000.0,
            &[0.0, 24_000.0, 30_000.0],
            &mut m,
            &mut p,
        );
        assert!((m[0] - 1.0).abs() < 1e-6);
        assert!(m[1] < 1e-6);
        assert!(m[2].is_nan());
    }

    #[test]
    fn edge_cases_match_the_reference() {
        assert_eq!(
            coefficients(BiquadType::Lowpass, 48_000.0, 24_000.0, 0.0, 1.0, 0.0),
            WIRE
        );
        assert_eq!(
            coefficients(BiquadType::Allpass, 48_000.0, 1000.0, 0.0, 0.0, 0.0),
            gain_only(-1.0)
        );
    }
}
