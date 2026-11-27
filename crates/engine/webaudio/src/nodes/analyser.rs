//! `AnalyserNode` (§1.8): passes its input through and keeps the last
//! 32768 frames down-mixed to mono; the control thread reads time-domain
//! data and, once per render quantum, the smoothed spectrum (Blackman
//! window, FFT, magnitude scaled by `1 / fftSize`, smoothing over time,
//! then decibels).

use std::any::Any;

use crate::QUANTUM;
use crate::fft::Fft;
use crate::graph::{ProcessCx, Processor};
use crate::mix::mono;

/// Largest `fftSize`.
pub const MAX_FFT: usize = 32_768;

/// `AnalyserNode`'s rendering state and settings.
#[derive(Debug)]
pub struct Analyser {
    /// `fftSize`.
    pub fft_size: usize,
    /// `minDecibels`.
    pub min_db: f64,
    /// `maxDecibels`.
    pub max_db: f64,
    /// `smoothingTimeConstant`.
    pub smoothing: f64,
    ring: Vec<f32>,
    /// Frames written.
    written: u64,
    /// The smoothed magnitudes (`fftSize / 2`).
    smoothed: Vec<f32>,
    /// The frame count at the last spectrum computation.
    last: Option<u64>,
    fft: Option<Fft>,
}

impl Default for Analyser {
    fn default() -> Self {
        Analyser {
            fft_size: 2048,
            min_db: -100.0,
            max_db: -30.0,
            smoothing: 0.8,
            ring: vec![0.0; MAX_FFT],
            written: 0,
            smoothed: vec![0.0; 1024],
            last: None,
            fft: None,
        }
    }
}

impl Analyser {
    /// Changes `fftSize` (a power of two in 32..=32768; checked by the
    /// caller); the smoothing history restarts.
    pub fn set_fft_size(&mut self, n: usize) {
        if n != self.fft_size {
            self.fft_size = n;
            self.smoothed = vec![0.0; n / 2];
            self.last = None;
            self.fft = None;
        }
    }

    /// The most recent `n` frames, oldest first.
    fn recent(&self, n: usize) -> Vec<f32> {
        let mut v = vec![0f32; n];
        let start = self.written as i64 - n as i64;
        for (i, out) in v.iter_mut().enumerate() {
            let at = start + i as i64;
            if at >= 0 {
                *out = self.ring[(at as usize) % MAX_FFT];
            }
        }
        v
    }

    /// `getFloatTimeDomainData`.
    pub fn float_time(&self, out: &mut [f32]) {
        let n = out.len().min(self.fft_size);
        let data = self.recent(self.fft_size);
        out[..n].copy_from_slice(&data[..n]);
    }

    /// `getByteTimeDomainData`.
    pub fn byte_time(&self, out: &mut [u8]) {
        let n = out.len().min(self.fft_size);
        let data = self.recent(self.fft_size);
        for (o, v) in out.iter_mut().zip(&data[..n]) {
            *o = (128.0 * (1.0 + f64::from(*v))).floor().clamp(0.0, 255.0) as u8;
        }
    }

    fn update_spectrum(&mut self) {
        if self.last == Some(self.written) {
            return;
        }
        self.last = Some(self.written);
        let n = self.fft_size;
        let mut re = self.recent(n);
        let mut im = vec![0f32; n];
        let a0 = 0.42;
        let a1 = 0.5;
        let a2 = 0.08;
        for (i, v) in re.iter_mut().enumerate() {
            let x = i as f64 / n as f64;
            let w = a0 - a1 * (2.0 * std::f64::consts::PI * x).cos()
                + a2 * (4.0 * std::f64::consts::PI * x).cos();
            *v = (f64::from(*v) * w) as f32;
        }
        let fft = self.fft.get_or_insert_with(|| Fft::new(n));
        fft.forward(&mut re, &mut im);
        let tau = self.smoothing as f32;
        for k in 0..n / 2 {
            let mag = (re[k] * re[k] + im[k] * im[k]).sqrt() / n as f32;
            let s = tau * self.smoothed[k] + (1.0 - tau) * mag;
            self.smoothed[k] = if s.is_finite() { s } else { 0.0 };
        }
    }

    /// `getFloatFrequencyData`.
    pub fn float_frequency(&mut self, out: &mut [f32]) {
        self.update_spectrum();
        for (o, v) in out.iter_mut().zip(&self.smoothed) {
            *o = if *v > 0.0 {
                20.0 * v.log10()
            } else {
                f32::NEG_INFINITY
            };
        }
    }

    /// `getByteFrequencyData`.
    pub fn byte_frequency(&mut self, out: &mut [u8]) {
        self.update_spectrum();
        let range = self.max_db - self.min_db;
        for (o, v) in out.iter_mut().zip(&self.smoothed) {
            let db = if *v > 0.0 {
                20.0 * f64::from(*v).log10()
            } else {
                f64::NEG_INFINITY
            };
            let b = (255.0 / range * (db - self.min_db)).floor();
            *o = if b.is_nan() {
                0
            } else {
                b.clamp(0.0, 255.0) as u8
            };
        }
    }
}

impl Processor for Analyser {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        let mut m = [0f32; QUANTUM];
        if !input.silent {
            mono(input, &mut m);
        }
        for (i, v) in m.iter().enumerate() {
            self.ring[((self.written + i as u64) as usize) % MAX_FFT] = *v;
        }
        self.written += QUANTUM as u64;
        cx.outputs[0].copy_from(input);
        !input.silent
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}
