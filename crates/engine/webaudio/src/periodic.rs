//! Band-limited wave tables for `OscillatorNode` (Web Audio §1.26,
//! `PeriodicWave`): one table per power-of-two number of partials, so an
//! oscillator at frequency `f` reads the table with the most partials
//! below the Nyquist frequency (no aliasing).

use std::sync::{Arc, OnceLock};

use crate::fft::Fft;

/// Samples per table period.
pub const TABLE_SIZE: usize = 4096;

/// The built-in oscillator shapes with a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// `square`.
    Square,
    /// `sawtooth`.
    Sawtooth,
    /// `triangle`.
    Triangle,
}

/// The tables of one periodic wave.
#[derive(Debug, Clone)]
pub struct WaveTables {
    /// (partials, `TABLE_SIZE + 1` samples: the first repeated at the end).
    tables: Vec<(usize, Vec<f32>)>,
}

impl WaveTables {
    /// Tables for Fourier coefficients `real` (cosine) and `imag` (sine);
    /// index 0 (DC) is ignored. `normalize`: peak 1 (the spec's default).
    pub fn new(real: &[f32], imag: &[f32], normalize: bool) -> WaveTables {
        let n = real.len().max(imag.len()).min(TABLE_SIZE / 2 + 1);
        let max_partials = n.saturating_sub(1).max(1);
        let fft = Fft::new(TABLE_SIZE);
        let mut tables = Vec::new();
        let mut p = 1usize;
        loop {
            let partials = p.min(max_partials);
            let mut re = vec![0f32; TABLE_SIZE];
            let mut im = vec![0f32; TABLE_SIZE];
            for k in 1..=partials.min(TABLE_SIZE / 2 - 1) {
                re[k] = real.get(k).copied().unwrap_or(0.0);
                im[k] = -imag.get(k).copied().unwrap_or(0.0);
            }
            fft.inverse(&mut re, &mut im);
            re.push(re[0]);
            tables.push((partials, re));
            if partials >= max_partials {
                break;
            }
            p *= 2;
        }
        if normalize {
            let peak = tables
                .last()
                .map_or(0.0, |(_, t)| t.iter().fold(0f32, |m, v| m.max(v.abs())));
            if peak > 0.0 {
                let s = 1.0 / peak;
                for (_, t) in &mut tables {
                    for v in t.iter_mut() {
                        *v *= s;
                    }
                }
            }
        }
        WaveTables { tables }
    }

    /// The table for an oscillator at `freq` Hz with this Nyquist
    /// frequency.
    pub fn table_for(&self, freq: f32, nyquist: f32) -> &[f32] {
        let f = freq.abs();
        let allowed = if f > 0.0 {
            (nyquist / f).floor() as usize
        } else {
            usize::MAX
        };
        let mut best = &self.tables[0].1;
        for (p, t) in &self.tables {
            if *p <= allowed.max(1) {
                best = t;
            }
        }
        best
    }

    /// The table with the most partials.
    pub fn full(&self) -> &[f32] {
        &self.tables[self.tables.len() - 1].1
    }
}

/// Linear interpolation in a table at phase `phase` (in periods, [0, 1)).
#[inline]
pub fn lookup(table: &[f32], phase: f64) -> f32 {
    let pos = phase * TABLE_SIZE as f64;
    let i = pos as usize % TABLE_SIZE;
    let f = (pos - pos.floor()) as f32;
    table[i] + (table[i + 1] - table[i]) * f
}

/// The Fourier coefficients of a built-in shape (sine terms only).
pub fn coefficients(shape: Shape, n: usize) -> Vec<f32> {
    let pi = std::f64::consts::PI;
    (0..n)
        .map(|k| {
            if k == 0 {
                return 0.0;
            }
            let kf = k as f64;
            let v = match shape {
                Shape::Square => 2.0 / (kf * pi) * (1.0 - (-1f64).powi(k as i32)),
                Shape::Sawtooth => 2.0 / (kf * pi) * (-1f64).powi(k as i32 + 1),
                Shape::Triangle => 8.0 * (kf * pi / 2.0).sin() / (kf * pi).powi(2),
            };
            v as f32
        })
        .collect()
}

/// The (shared) tables of a built-in shape.
pub fn builtin(shape: Shape) -> Arc<WaveTables> {
    static TABLES: [OnceLock<Arc<WaveTables>>; 3] =
        [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let i = shape as usize;
    TABLES[i]
        .get_or_init(|| {
            let imag = coefficients(shape, TABLE_SIZE / 2);
            Arc::new(WaveTables::new(&[0.0], &imag, true))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_band_limited_and_normalized() {
        let t = builtin(Shape::Square);
        let full = t.full();
        let peak = full.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((peak - 1.0).abs() < 1e-5);
        // At 10 kHz and 48 kHz, two partials fit: the table has 2.
        let low = t.table_for(10_000.0, 24_000.0);
        assert!(!std::ptr::eq(low.as_ptr(), full.as_ptr()));
        // A sine wave from one coefficient.
        let s = WaveTables::new(&[0.0, 0.0], &[0.0, 1.0], true);
        let v = lookup(s.full(), 0.25);
        assert!((v - 1.0).abs() < 1e-4);
    }
}
