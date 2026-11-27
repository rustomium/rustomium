//! `DynamicsCompressorNode` (§1.19): a soft-knee compression curve, a
//! detector with attack and release, makeup gain `(1 / curve(1))^0.6`
//! and a 6 ms look-ahead, following the processing steps of the spec.
//! Params (k-rate): threshold, knee, ratio, attack, release.

use std::any::Any;

use crate::QUANTUM;
use crate::graph::{ProcessCx, Processor};

fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn lin_to_db(v: f64) -> f64 {
    if v <= 0.0 { -1000.0 } else { 20.0 * v.log10() }
}

/// The static curve in dB: identity below the threshold, a quadratic knee
/// above it for `knee` dB, then slope `1 / ratio`.
fn curve_db(x: f64, threshold: f64, knee: f64, ratio: f64) -> f64 {
    let slope = 1.0 / ratio.max(1.0);
    if x < threshold {
        x
    } else if knee > 0.0 && x < threshold + knee {
        x + (slope - 1.0) * (x - threshold).powi(2) / (2.0 * knee)
    } else {
        let at_knee_end = threshold + knee + (slope - 1.0) * knee / 2.0;
        at_knee_end + (x - threshold - knee) * slope
    }
}

/// The curve applied to a linear magnitude.
fn curve(x: f64, threshold: f64, knee: f64, ratio: f64) -> f64 {
    db_to_lin(curve_db(lin_to_db(x), threshold, knee, ratio))
}

/// Look-ahead.
const PRE_DELAY: f64 = 0.006;

#[derive(Debug)]
pub(crate) struct Compressor {
    detector_average: f64,
    compressor_gain: f64,
    /// `reduction` (dB), read by the control thread.
    pub reduction: f32,
    delay: Vec<Vec<f32>>,
    delay_pos: usize,
    delay_len: usize,
    tail: usize,
}

impl Compressor {
    pub(crate) fn new(sample_rate: f32) -> Compressor {
        Compressor {
            detector_average: 1.0,
            compressor_gain: 1.0,
            reduction: 0.0,
            delay: Vec::new(),
            delay_pos: 0,
            delay_len: ((PRE_DELAY * f64::from(sample_rate)) as usize).max(1),
            tail: 0,
        }
    }
}

impl Processor for Compressor {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        if input.silent {
            if self.tail == 0 {
                cx.outputs[0].make_silent();
                self.reduction = 0.0;
                return false;
            }
            self.tail = self.tail.saturating_sub(QUANTUM);
        } else {
            self.tail = self.delay_len + 2 * cx.sample_rate as usize;
        }
        let n = if input.silent {
            self.delay.len().max(1)
        } else {
            input.channels()
        };
        while self.delay.len() < n {
            self.delay.push(vec![0.0; self.delay_len]);
        }
        let sr = f64::from(cx.sample_rate);
        let threshold = f64::from(cx.param(0).at(0));
        let knee = f64::from(cx.param(1).at(0));
        let ratio = f64::from(cx.param(2).at(0));
        let attack = (f64::from(cx.param(3).at(0)) * sr).max(1.0);
        let release = (f64::from(cx.param(4).at(0)) * sr).max(1.0);
        let makeup = (1.0 / curve(1.0, threshold, knee, ratio)).powf(0.6);
        // Attack: the gain moves towards the detector by this fraction per
        // sample; release: it recovers 40 dB per release time.
        let attack_rate = 1.0 - (-1.0 / attack).exp();
        let release_rate = db_to_lin(40.0 / release);
        let out = &mut cx.outputs[0];
        out.reset(n);
        out.silent = false;
        let mut metering = 0.0;
        for i in 0..QUANTUM {
            let mut peak = 0f64;
            for c in 0..n {
                let x = if input.silent {
                    0.0
                } else {
                    f64::from(input.ch[c][i])
                };
                peak = peak.max(x.abs());
            }
            let attenuation = if peak < 0.0001 {
                1.0
            } else {
                curve(peak, threshold, knee, ratio) / peak
            };
            let releasing = attenuation > self.compressor_gain;
            // Detector curve: faster for deeper attenuation.
            let detector_rate = 1.0 - (-1.0 / (0.002 * sr * attenuation.clamp(0.05, 1.0))).exp();
            self.detector_average += (attenuation - self.detector_average) * detector_rate;
            self.detector_average = self.detector_average.min(1.0);
            if releasing {
                self.compressor_gain = (self.compressor_gain * release_rate).min(1.0);
            } else {
                self.compressor_gain +=
                    (self.detector_average - self.compressor_gain) * attack_rate;
            }
            let reduction_gain = self.compressor_gain * makeup;
            metering = lin_to_db(self.compressor_gain);
            for c in 0..n {
                let x = if input.silent { 0.0 } else { input.ch[c][i] };
                let d = &mut self.delay[c];
                let delayed = d[self.delay_pos];
                d[self.delay_pos] = x;
                out.ch[c][i] = (f64::from(delayed) * reduction_gain) as f32;
            }
            self.delay_pos = (self.delay_pos + 1) % self.delay_len;
        }
        self.reduction = metering as f32;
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
    fn curve_is_continuous() {
        let (t, k, r) = (-24.0, 30.0, 12.0);
        assert_eq!(curve_db(-30.0, t, k, r), -30.0);
        let a = curve_db(t + k - 1e-9, t, k, r);
        let b = curve_db(t + k + 1e-9, t, k, r);
        assert!((a - b).abs() < 1e-6);
        assert!(curve_db(0.0, t, k, r) < 0.0);
    }
}
