//! Time stretching for `playbackRate` with `preservesPitch` (the default):
//! WSOLA (waveform-similarity overlap-add). The input is cut into
//! overlapping Hann-windowed frames taken `rate` times further apart than
//! they are laid down in the output; each frame's start is moved within a
//! small window to where it best continues the previous one (highest
//! cross-correlation), so speech and music keep their pitch without
//! phasing clicks.

use std::collections::VecDeque;

/// Frame length in seconds (20 ms).
const FRAME_SECONDS: f64 = 0.02;
/// Search radius in seconds (±5 ms).
const SEARCH_SECONDS: f64 = 0.005;

/// A time stretcher for one stream.
#[derive(Debug)]
pub(crate) struct Stretch {
    channels: usize,
    /// Frame length and output hop (half a frame) in frames.
    n: usize,
    hop: usize,
    search: usize,
    window: Vec<f32>,
    rate: f64,
    /// Buffered input (interleaved).
    input: Vec<f32>,
    /// Ideal start of the next analysis frame, in frames from `input`'s
    /// start.
    next: f64,
    /// Start of the previous chosen frame.
    prev: Option<usize>,
    /// The overlap-add accumulator (`n` frames, interleaved).
    acc: Vec<f32>,
    output: VecDeque<f32>,
}

impl Stretch {
    pub(crate) fn new(sample_rate: u32, channels: u32, rate: f64) -> Stretch {
        let channels = channels.clamp(1, 8) as usize;
        let n = ((f64::from(sample_rate) * FRAME_SECONDS) as usize).max(16) & !1;
        let hop = n / 2;
        // A periodic Hann window: shifted copies at half a frame sum to 1.
        let window = (0..n)
            .map(|i| {
                let x = std::f64::consts::TAU * i as f64 / n as f64;
                (0.5 - 0.5 * x.cos()) as f32
            })
            .collect();
        Stretch {
            channels,
            n,
            hop,
            search: ((f64::from(sample_rate) * SEARCH_SECONDS) as usize).max(2),
            window,
            rate: rate.clamp(1.0 / 16.0, 16.0),
            input: Vec::new(),
            next: 0.0,
            prev: None,
            acc: vec![0.0; n * channels],
            output: VecDeque::new(),
        }
    }

    fn frames(&self) -> usize {
        self.input.len() / self.channels
    }

    /// The mono sum of input frame `i` (for the similarity search).
    fn mono(&self, i: usize) -> f32 {
        let c = self.channels;
        self.input[i * c..(i + 1) * c].iter().sum()
    }

    /// Cross-correlation of `len` frames at `a` and `b` (every other frame:
    /// the search is a heuristic).
    fn similarity(&self, a: usize, b: usize, len: usize) -> f32 {
        let mut s = 0.0;
        let mut i = 0;
        while i < len {
            s += self.mono(a + i) * self.mono(b + i);
            i += 2;
        }
        s
    }

    /// Appends input frames (interleaved) and stretches what it can.
    pub(crate) fn push(&mut self, input: &[f32]) {
        let whole = input.len() / self.channels * self.channels;
        self.input.extend_from_slice(&input[..whole]);
        self.run();
    }

    fn run(&mut self) {
        let (n, hop, c) = (self.n, self.hop, self.channels);
        loop {
            let ideal = self.next.round() as usize;
            let lo = ideal.saturating_sub(self.search);
            let hi = ideal + self.search;
            let target = self.prev.map(|p| p + hop);
            let need = hi.max(target.unwrap_or(0)) + n;
            if need > self.frames() {
                return;
            }
            // The frame start in [lo, hi] that best continues the last one.
            let start = match target {
                Some(t) => {
                    let mut best = ideal;
                    let mut score = f32::NEG_INFINITY;
                    let mut s = lo;
                    while s <= hi {
                        let v = self.similarity(t, s, hop);
                        if v > score {
                            score = v;
                            best = s;
                        }
                        s += 2;
                    }
                    best
                }
                None => ideal,
            };
            for i in 0..n {
                let w = self.window[i];
                for ch in 0..c {
                    self.acc[i * c + ch] += w * self.input[(start + i) * c + ch];
                }
            }
            self.output.extend(self.acc[..hop * c].iter().copied());
            self.acc.copy_within(hop * c.., 0);
            let tail = self.acc.len() - hop * c;
            self.acc[tail..].fill(0.0);
            self.prev = Some(start);
            self.next += hop as f64 * self.rate;
            // Drop input no later frame can use.
            let keep_from = (self.next as usize).saturating_sub(self.search).min(start);
            if keep_from > 0 {
                self.input.drain(..keep_from * c);
                self.next -= keep_from as f64;
                self.prev = Some(start - keep_from);
            }
        }
    }

    /// Output frames ready.
    pub(crate) fn ready(&self) -> usize {
        self.output.len() / self.channels
    }

    /// Moves up to `out.len() / channels` frames into `out`; returns how
    /// many.
    pub(crate) fn pull(&mut self, out: &mut [f32]) -> usize {
        let c = self.channels;
        let frames = (out.len() / c).min(self.ready());
        for (o, v) in out[..frames * c]
            .iter_mut()
            .zip(self.output.drain(..frames * c))
        {
            *o = v;
        }
        frames
    }

    /// Forgets everything buffered (a seek).
    pub(crate) fn reset(&mut self) {
        self.input.clear();
        self.output.clear();
        self.acc.fill(0.0);
        self.next = 0.0;
        self.prev = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: f64, freq: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (std::f64::consts::TAU * freq * i as f64 / rate).sin() as f32 * 0.5)
            .collect()
    }

    fn crossings(v: &[f32]) -> usize {
        v.windows(2)
            .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
            .count()
    }

    #[test]
    fn duration_follows_the_rate_and_pitch_stays() {
        for rate in [0.5, 1.5, 2.0] {
            let mut s = Stretch::new(8_000, 1, rate);
            let input = tone(8_000.0, 440.0, 16_000);
            for chunk in input.chunks(1000) {
                s.push(chunk);
            }
            let mut out = vec![0.0; s.ready()];
            let n = s.pull(&mut out);
            let expect = 16_000.0 / rate;
            assert!(
                (n as f64 - expect).abs() < expect * 0.05 + 400.0,
                "rate {rate}: {n} frames, expected about {expect}"
            );
            // Same pitch: about 880 sign changes per second of output.
            let mid = &out[400..n - 400];
            let per_second = crossings(mid) as f64 / (mid.len() as f64 / 8_000.0);
            assert!(
                (per_second - 880.0).abs() < 40.0,
                "rate {rate}: {per_second} crossings/s"
            );
            // No clicks: neighbouring samples stay close for a 440 Hz tone.
            let max_step = mid
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0f32, f32::max);
            assert!(max_step < 0.3, "rate {rate}: step {max_step}");
        }
    }

    #[test]
    fn reset_forgets_buffered_audio() {
        let mut s = Stretch::new(48_000, 2, 1.25);
        s.push(&tone(48_000.0, 440.0, 9_600));
        assert!(s.ready() > 0);
        s.reset();
        assert_eq!(s.ready(), 0);
        s.push(&[0.0; 4]);
        assert_eq!(s.ready(), 0);
    }
}
