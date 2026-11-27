//! `ConvolverNode` (§1.18): uniformly partitioned convolution in the
//! frequency domain (overlap-save, partitions of one render quantum,
//! 256-point FFTs), with the spec's normalization of the response.
//!
//! Channel routing: a mono response convolves each input channel; a
//! stereo response gives left and right (from a mono input, or channel by
//! channel); a four-channel response is "true stereo" (LL, LR, RL, RR).

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::fft::Fft;
use crate::graph::{ProcessCx, Processor};
use crate::{AudioData, QUANTUM};

const N: usize = 2 * QUANTUM;

/// The partitioned spectra of a response.
#[derive(Debug)]
pub struct Response {
    /// Per response channel, per partition: (re, im) of 256 bins.
    parts: Vec<Vec<(Vec<f32>, Vec<f32>)>>,
    /// Length in frames.
    len: usize,
}

/// The spec's normalization scale (§1.18.5).
pub fn normalization_scale(data: &AudioData) -> f32 {
    const GAIN_CALIBRATION: f64 = 0.00125;
    const GAIN_CALIBRATION_SAMPLE_RATE: f64 = 44_100.0;
    const MIN_POWER: f64 = 0.000_125;
    let channels = data.channels.len();
    let len = data.length();
    let mut power = 0f64;
    for c in &data.channels {
        for v in c {
            power += f64::from(*v) * f64::from(*v);
        }
    }
    let mut power = (power / (channels.max(1) * len.max(1)) as f64).sqrt();
    if !power.is_finite() || power.is_nan() || power < MIN_POWER {
        power = MIN_POWER;
    }
    let mut scale = 1.0 / power * GAIN_CALIBRATION;
    if data.sample_rate > 0.0 {
        scale *= GAIN_CALIBRATION_SAMPLE_RATE / f64::from(data.sample_rate);
    }
    if channels == 4 {
        scale *= 0.5;
    }
    scale as f32
}

impl Response {
    /// Prepares `data` (1, 2 or 4 channels), normalized if asked.
    pub fn new(data: &AudioData, normalize: bool) -> Response {
        let fft = Fft::new(N);
        let scale = if normalize {
            normalization_scale(data)
        } else {
            1.0
        };
        let len = data.length();
        let parts = data
            .channels
            .iter()
            .map(|ch| {
                ch.chunks(QUANTUM)
                    .map(|chunk| {
                        let mut re = vec![0f32; N];
                        let mut im = vec![0f32; N];
                        for (r, v) in re.iter_mut().zip(chunk) {
                            *r = v * scale;
                        }
                        fft.forward(&mut re, &mut im);
                        (re, im)
                    })
                    .collect()
            })
            .collect();
        Response { parts, len }
    }

    fn channels(&self) -> usize {
        self.parts.len()
    }
}

/// `ConvolverNode`.
#[derive(Debug)]
pub(crate) struct Convolver {
    response: Option<Arc<Response>>,
    fft: Fft,
    /// Per input channel: the previous input block.
    prev: Vec<Vec<f32>>,
    /// Per input channel: spectra of recent input blocks (newest first).
    history: Vec<VecDeque<(Vec<f32>, Vec<f32>)>>,
    tail: usize,
}

impl Convolver {
    pub(crate) fn new() -> Convolver {
        Convolver {
            response: None,
            fft: Fft::new(N),
            prev: Vec::new(),
            history: Vec::new(),
            tail: 0,
        }
    }

    pub(crate) fn set_response(&mut self, r: Option<Arc<Response>>) {
        self.response = r;
        self.prev.clear();
        self.history.clear();
        self.tail = 0;
    }

    /// Output block of convolving input channel `c`'s history with
    /// response channel `k`, added into `out`.
    fn convolve(
        &self,
        c: usize,
        k: usize,
        out: &mut [f32; QUANTUM],
        re: &mut [f32],
        im: &mut [f32],
    ) {
        let Some(r) = &self.response else { return };
        re.fill(0.0);
        im.fill(0.0);
        for (x, h) in self.history[c].iter().zip(&r.parts[k]) {
            for b in 0..N {
                re[b] += x.0[b] * h.0[b] - x.1[b] * h.1[b];
                im[b] += x.0[b] * h.1[b] + x.1[b] * h.0[b];
            }
        }
        self.fft.inverse(re, im);
        let s = 1.0 / N as f32;
        for i in 0..QUANTUM {
            out[i] += re[QUANTUM + i] * s;
        }
    }
}

impl Processor for Convolver {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let Some(r) = self.response.clone() else {
            cx.outputs[0].make_silent();
            return false;
        };
        let input = &cx.inputs[0];
        if input.silent {
            if self.tail == 0 {
                cx.outputs[0].make_silent();
                return false;
            }
            self.tail = self.tail.saturating_sub(QUANTUM);
        } else {
            self.tail = r.len + QUANTUM;
        }
        let n_in = if input.silent {
            self.prev.len().max(1)
        } else {
            input.channels().min(2)
        };
        let parts = r.parts.first().map_or(0, Vec::len);
        while self.prev.len() < n_in {
            self.prev.push(vec![0.0; QUANTUM]);
            self.history.push(VecDeque::new());
        }
        for c in 0..n_in {
            let mut re = vec![0f32; N];
            let mut im = vec![0f32; N];
            re[..QUANTUM].copy_from_slice(&self.prev[c]);
            if !input.silent {
                let src = input.ch.get(c).unwrap_or(&input.ch[0]);
                re[QUANTUM..].copy_from_slice(src);
                self.prev[c].copy_from_slice(src);
            } else {
                self.prev[c].fill(0.0);
            }
            self.fft.forward(&mut re, &mut im);
            let h = &mut self.history[c];
            h.push_front((re, im));
            h.truncate(parts);
        }
        let n_out = match r.channels() {
            1 => n_in,
            _ => 2,
        };
        let mut blocks = vec![[0f32; QUANTUM]; n_out];
        let (mut re, mut im) = (vec![0f32; N], vec![0f32; N]);
        match (r.channels(), n_in) {
            (1, _) => {
                for (c, b) in blocks.iter_mut().enumerate() {
                    self.convolve(c, 0, b, &mut re, &mut im);
                }
            }
            (2, 1) => {
                self.convolve(0, 0, &mut blocks[0], &mut re, &mut im);
                self.convolve(0, 1, &mut blocks[1], &mut re, &mut im);
            }
            (4, 1) => {
                // A mono input is up-mixed to stereo for true stereo.
                self.convolve(0, 0, &mut blocks[0], &mut re, &mut im);
                self.convolve(0, 2, &mut blocks[0], &mut re, &mut im);
                self.convolve(0, 1, &mut blocks[1], &mut re, &mut im);
                self.convolve(0, 3, &mut blocks[1], &mut re, &mut im);
            }
            (2, _) => {
                self.convolve(0, 0, &mut blocks[0], &mut re, &mut im);
                self.convolve(1, 1, &mut blocks[1], &mut re, &mut im);
            }
            _ => {
                // True stereo: L = inL*LL + inR*RL, R = inL*LR + inR*RR.
                self.convolve(0, 0, &mut blocks[0], &mut re, &mut im);
                self.convolve(1, 2, &mut blocks[0], &mut re, &mut im);
                self.convolve(0, 1, &mut blocks[1], &mut re, &mut im);
                self.convolve(1, 3, &mut blocks[1], &mut re, &mut im);
            }
        }
        let out = &mut cx.outputs[0];
        out.reset(n_out);
        out.silent = false;
        for (o, b) in out.ch.iter_mut().zip(&blocks) {
            o.copy_from_slice(b);
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}
