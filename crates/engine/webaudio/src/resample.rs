//! Offline sample-rate conversion for `decodeAudioData` (the decoded file
//! is resampled to the context's rate): windowed-sinc interpolation, 16
//! zero crossings each side, low-passed at the lower Nyquist frequency.

use crate::AudioData;

/// Zero crossings of the kernel on each side.
const HALF: f64 = 16.0;

fn kernel(x: f64, cutoff: f64, half: f64) -> f64 {
    if x.abs() >= half {
        return 0.0;
    }
    let pi = std::f64::consts::PI;
    let sinc = if x == 0.0 {
        1.0
    } else {
        (pi * cutoff * x).sin() / (pi * cutoff * x)
    };
    // Blackman window over [-half, half].
    let w = 0.42 + 0.5 * (pi * x / half).cos() + 0.08 * (2.0 * pi * x / half).cos();
    cutoff * sinc * w
}

/// `data` at `rate` frames per second (a copy when the rate matches).
pub fn to_rate(data: &AudioData, rate: f32) -> AudioData {
    let from = f64::from(data.sample_rate);
    let to = f64::from(rate);
    if data.length() == 0
        || from.is_nan()
        || from <= 0.0
        || to.is_nan()
        || to <= 0.0
        || (from - to).abs() < 1e-6
    {
        return AudioData {
            channels: data.channels.clone(),
            sample_rate: rate,
        };
    }
    let ratio = to / from;
    let len = data.length();
    let out_len = ((len as f64) * ratio).ceil() as usize;
    let cutoff = ratio.min(1.0);
    let half = HALF / cutoff;
    let channels = data
        .channels
        .iter()
        .map(|x| {
            (0..out_len)
                .map(|j| {
                    let t = j as f64 / ratio;
                    let lo = (t - half).floor().max(0.0) as usize;
                    let hi = ((t + half).ceil() as usize).min(len - 1);
                    let mut acc = 0.0;
                    for (k, v) in x.iter().enumerate().take(hi + 1).skip(lo) {
                        acc += f64::from(*v) * kernel(t - k as f64, cutoff, half);
                    }
                    acc as f32
                })
                .collect()
        })
        .collect();
    AudioData {
        channels,
        sample_rate: rate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_survives_resampling() {
        let from = 44_100.0f32;
        let tone: Vec<f32> = (0..4410)
            .map(|i| (2.0 * std::f64::consts::PI * 440.0 * i as f64 / f64::from(from)).sin() as f32)
            .collect();
        let out = to_rate(
            &AudioData {
                channels: vec![tone],
                sample_rate: from,
            },
            48_000.0,
        );
        assert_eq!(out.length(), 4800);
        for k in 100..4700 {
            let want = (2.0 * std::f64::consts::PI * 440.0 * k as f64 / 48_000.0).sin();
            assert!(
                (f64::from(out.channels[0][k]) - want).abs() < 2e-3,
                "frame {k}"
            );
        }
    }
}
