//! Sample-rate conversion and channel mapping for the mixer.
//!
//! A linear interpolator: cheap, adequate for M0 plumbing and tests, and
//! audibly worse than a windowed-sinc resampler for music. To be replaced
//! by `rubato` (MIT, safe Rust) when `<audio>` plays real content (M1).

/// Converts one stream's frames from its rate and channel count to the
/// output's.
#[derive(Debug)]
pub(crate) struct Resampler {
    in_channels: usize,
    out_channels: usize,
    /// Input frames per output frame.
    step: f64,
    /// Buffered input frames (interleaved), oldest first.
    buf: Vec<f32>,
    /// Position of the next output frame, in frames from `buf`'s start.
    pos: f64,
}

impl Resampler {
    pub(crate) fn new(in_rate: u32, in_channels: u32, out_rate: u32, out_channels: u32) -> Self {
        Resampler {
            in_channels: in_channels.max(1) as usize,
            out_channels: out_channels.max(1) as usize,
            step: f64::from(in_rate.max(1)) / f64::from(out_rate.max(1)),
            buf: Vec::new(),
            pos: 0.0,
        }
    }

    fn buffered(&self) -> usize {
        self.buf.len() / self.in_channels
    }

    /// Input frames to add before `out_frames` output frames can be made.
    pub(crate) fn input_needed(&self, out_frames: usize) -> usize {
        // Output frame k reads input frames floor(pos + k·step) and the one
        // after it.
        let last = self.pos + (out_frames.max(1) - 1) as f64 * self.step;
        let need = last.floor() as usize + 2;
        need.saturating_sub(self.buffered())
    }

    /// Appends input frames (interleaved, the input's channel count).
    pub(crate) fn push(&mut self, input: &[f32]) {
        self.buf.extend_from_slice(input);
    }

    /// Writes up to `out.len() / out_channels` output frames into `out`
    /// (interleaved) and returns how many it made.
    pub(crate) fn pull(&mut self, out: &mut [f32]) -> usize {
        let (ic, oc) = (self.in_channels, self.out_channels);
        let frames = out.len() / oc;
        let buffered = self.buffered();
        let mut made = 0;
        let mut frame = [0f32; 8];
        while made < frames {
            let i = self.pos.floor() as usize;
            if i + 1 >= buffered {
                break;
            }
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (
                &self.buf[i * ic..(i + 1) * ic],
                &self.buf[(i + 1) * ic..(i + 2) * ic],
            );
            for c in 0..ic.min(8) {
                frame[c] = a[c] + (b[c] - a[c]) * t;
            }
            map_channels(&frame[..ic.min(8)], &mut out[made * oc..(made + 1) * oc]);
            made += 1;
            self.pos += self.step;
        }
        // Drop the input frames no later output frame needs.
        let consumed = (self.pos.floor() as usize).min(buffered);
        self.buf.drain(..consumed * ic);
        self.pos -= consumed as f64;
        made
    }
}

/// Maps one frame to another channel count: mono is copied to every
/// output channel, many channels are averaged into mono, otherwise the
/// first channels are kept (front left/right of 5.1) and missing ones are
/// silent.
pub(crate) fn map_channels(input: &[f32], out: &mut [f32]) {
    match (input.len(), out.len()) {
        (a, b) if a == b => out.copy_from_slice(input),
        (1, _) => out.fill(input[0]),
        (n, 1) => out[0] = input.iter().sum::<f32>() / n as f32,
        (n, m) => {
            for (c, o) in out.iter_mut().enumerate() {
                *o = if c < n.min(m) { input[c] } else { 0.0 };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_rate_passes_samples_through() {
        let mut r = Resampler::new(48_000, 2, 48_000, 2);
        let input: Vec<f32> = (0..20).map(|i| i as f32).collect();
        assert_eq!(r.input_needed(4), 5);
        r.push(&input[..10]);
        let mut out = [0f32; 8];
        assert_eq!(r.pull(&mut out), 4);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        r.push(&input[10..]);
        assert_eq!(r.pull(&mut out), 4);
        assert_eq!(out[0], 8.0);
    }

    #[test]
    fn upsampling_interpolates_and_keeps_pace() {
        let mut r = Resampler::new(24_000, 1, 48_000, 1);
        let mut total_out = 0;
        let mut fed = 0usize;
        for _ in 0..50 {
            let need = r.input_needed(480);
            let input: Vec<f32> = (fed..fed + need).map(|i| (i % 2) as f32).collect();
            fed += need;
            r.push(&input);
            let mut out = vec![0f32; 480];
            let n = r.pull(&mut out);
            assert_eq!(n, 480);
            assert!(out.iter().all(|v| (0.0..=1.0).contains(v)));
            total_out += n;
        }
        // Two output frames per input frame.
        assert!(
            (fed as i64 * 2 - total_out as i64).abs() <= 4,
            "{fed} {total_out}"
        );
    }

    #[test]
    fn channels_are_mapped() {
        let mut out = [0f32; 2];
        map_channels(&[0.5], &mut out);
        assert_eq!(out, [0.5, 0.5]);
        let mut mono = [0f32; 1];
        map_channels(&[0.2, 0.4], &mut mono);
        assert!((mono[0] - 0.3).abs() < 1e-6);
        map_channels(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6], &mut out);
        assert_eq!(out, [0.1, 0.2]);
        let mut six = [9f32; 6];
        map_channels(&[0.1, 0.2], &mut six);
        assert_eq!(six, [0.1, 0.2, 0.0, 0.0, 0.0, 0.0]);
    }
}
