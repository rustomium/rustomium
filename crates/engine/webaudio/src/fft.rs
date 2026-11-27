//! A radix-2 complex FFT (iterative, in place), for the analyser, the
//! convolver and the periodic-wave tables. Sizes are powers of two from 2
//! to 2^16; twiddles are computed in `f64` once per size.

/// A transform of one size.
#[derive(Debug, Clone)]
pub struct Fft {
    n: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<u32>,
}

impl Fft {
    /// A transform of `n` points (`n` a power of two, at least 2).
    pub fn new(n: usize) -> Fft {
        assert!(
            n.is_power_of_two() && n >= 2,
            "FFT size must be a power of two"
        );
        let half = n / 2;
        let mut cos = Vec::with_capacity(half);
        let mut sin = Vec::with_capacity(half);
        for k in 0..half {
            let a = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
            cos.push(a.cos() as f32);
            sin.push(a.sin() as f32);
        }
        let bits = n.trailing_zeros();
        let rev = (0..n as u32)
            .map(|i| i.reverse_bits() >> (32 - bits))
            .collect();
        Fft { n, cos, sin, rev }
    }

    /// The size.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Never empty.
    pub fn is_empty(&self) -> bool {
        false
    }

    fn permute(&self, re: &mut [f32], im: &mut [f32]) {
        for i in 0..self.n {
            let j = self.rev[i] as usize;
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
    }

    fn butterflies(&self, re: &mut [f32], im: &mut [f32], sign: f32) {
        let n = self.n;
        let mut size = 2;
        while size <= n {
            let half = size / 2;
            let step = n / size;
            for start in (0..n).step_by(size) {
                for k in 0..half {
                    let wr = self.cos[k * step];
                    let wi = sign * self.sin[k * step];
                    let a = start + k;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            size *= 2;
        }
    }

    /// Forward transform: `X[k] = Σ x[n] e^{-2πikn/N}` (no scaling).
    pub fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        debug_assert!(re.len() == self.n && im.len() == self.n);
        self.permute(re, im);
        self.butterflies(re, im, 1.0);
    }

    /// Inverse transform without the `1/N` scaling.
    pub fn inverse(&self, re: &mut [f32], im: &mut [f32]) {
        debug_assert!(re.len() == self.n && im.len() == self.n);
        self.permute(re, im);
        self.butterflies(re, im, -1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::Fft;

    #[test]
    fn matches_a_direct_dft_and_inverts() {
        let n = 64;
        let fft = Fft::new(n);
        let x: Vec<f32> = (0..n).map(|i| ((i * 7 % 13) as f32 - 6.0) / 6.0).collect();
        let (mut re, mut im) = (x.clone(), vec![0.0; n]);
        fft.forward(&mut re, &mut im);
        for k in 0..n {
            let (mut sr, mut si) = (0f64, 0f64);
            for (i, v) in x.iter().enumerate() {
                let a = -2.0 * std::f64::consts::PI * (k * i) as f64 / n as f64;
                sr += f64::from(*v) * a.cos();
                si += f64::from(*v) * a.sin();
            }
            assert!((f64::from(re[k]) - sr).abs() < 1e-4, "re {k}");
            assert!((f64::from(im[k]) - si).abs() < 1e-4, "im {k}");
        }
        fft.inverse(&mut re, &mut im);
        for i in 0..n {
            assert!((re[i] / n as f32 - x[i]).abs() < 1e-5);
        }
    }
}
