//! Sample-rate conversion and channel mapping (the mixer's per-stream
//! conversion to the output format, and `playbackRate` without pitch
//! preservation in the media process).
//!
//! Rates are converted with `rubato`'s asynchronous windowed-sinc
//! resampler (MIT OR Apache-2.0, safe Rust), whose ratio can change while
//! it runs. A stream already at the output rate is only channel-mapped.

use std::collections::VecDeque;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Adjustable as _, Async, FixedAsync, Indexing, Resampler as _, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};

/// Input frames per resampler run.
const CHUNK: usize = 256;

/// Converts one stream's frames from its rate and channel count to the
/// output's. Push input, pull output; the converter buffers what is in
/// between.
pub(crate) struct Resampler {
    in_channels: usize,
    out_channels: usize,
    /// `None`: same rate, channels only.
    engine: Option<Async<f32>>,
    /// Input frames not yet converted (interleaved, input channels).
    input: Vec<f32>,
    /// Converted frames not yet pulled (interleaved, output channels).
    output: VecDeque<f32>,
    /// One run's output (interleaved, input channels).
    scratch: Vec<f32>,
    frame: Vec<f32>,
}

impl std::fmt::Debug for Resampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resampler")
            .field("in_channels", &self.in_channels)
            .field("out_channels", &self.out_channels)
            .field("resampling", &self.engine.is_some())
            .finish_non_exhaustive()
    }
}

/// A sinc resampler for `ratio` (output rate / input rate) that may later
/// be set to anything within `max_relative` of it.
fn engine(ratio: f64, max_relative: f64, channels: usize) -> Option<Async<f32>> {
    let params = SincInterpolationParameters {
        sinc_len: 64,
        f_cutoff: None,
        oversampling_factor: 128,
        interpolation: SincInterpolationType::Linear,
        window: WindowFunction::BlackmanHarris2,
    };
    Async::new_sinc(
        ratio,
        max_relative,
        &params,
        CHUNK,
        channels,
        FixedAsync::Input,
    )
    .ok()
}

impl Resampler {
    pub(crate) fn new(in_rate: u32, in_channels: u32, out_rate: u32, out_channels: u32) -> Self {
        let in_channels = in_channels.clamp(1, 8) as usize;
        let ratio = f64::from(out_rate.max(1)) / f64::from(in_rate.max(1));
        let engine = if in_rate == out_rate {
            None
        } else {
            engine(ratio, 1.1, in_channels)
        };
        Resampler {
            in_channels,
            out_channels: out_channels.clamp(1, 8) as usize,
            engine,
            input: Vec::new(),
            output: VecDeque::new(),
            scratch: Vec::new(),
            frame: vec![0.0; 8],
        }
    }

    /// A converter whose ratio (output frames per input frame) changes
    /// while it runs, within 1/16–16: `playbackRate` by resampling.
    pub(crate) fn variable(channels: u32) -> Self {
        let channels = channels.clamp(1, 8) as usize;
        Resampler {
            in_channels: channels,
            out_channels: channels,
            engine: engine(1.0, 16.0, channels),
            input: Vec::new(),
            output: VecDeque::new(),
            scratch: Vec::new(),
            frame: vec![0.0; 8],
        }
    }

    /// Sets the ratio of a [`Resampler::variable`] converter (clamped to
    /// 1/16–16).
    pub(crate) fn set_ratio(&mut self, ratio: f64) {
        if let Some(e) = &mut self.engine
            && ratio.is_finite()
        {
            let _ = e.set_resample_ratio(ratio.clamp(1.0 / 16.0, 16.0), false);
        }
    }

    fn ratio(&self) -> f64 {
        self.engine.as_ref().map_or(1.0, |e| e.resample_ratio())
    }

    fn buffered_out(&self) -> usize {
        self.output.len() / self.out_channels
    }

    fn buffered_in(&self) -> usize {
        self.input.len() / self.in_channels
    }

    /// Input frames to add before `out_frames` output frames can be made
    /// (an estimate that errs on the side of more).
    pub(crate) fn input_needed(&self, out_frames: usize) -> usize {
        let missing = out_frames.saturating_sub(self.buffered_out());
        if missing == 0 {
            return 0;
        }
        match &self.engine {
            None => missing.saturating_sub(self.buffered_in()),
            Some(e) => {
                let need = (missing as f64 / self.ratio()).ceil() as usize + e.input_frames_next();
                need.saturating_sub(self.buffered_in())
            }
        }
    }

    /// Appends input frames (interleaved, the input's channel count) and
    /// converts what it can.
    pub(crate) fn push(&mut self, input: &[f32]) {
        let ic = self.in_channels;
        let whole = input.len() / ic * ic;
        if self.engine.is_none() {
            for frame in input[..whole].chunks_exact(ic) {
                self.emit(frame);
            }
            return;
        }
        self.input.extend_from_slice(&input[..whole]);
        self.run(None);
    }

    /// Converts the input that is left, padding with silence (the end of
    /// a stream).
    pub(crate) fn flush(&mut self) {
        if self.engine.is_some() && self.buffered_in() > 0 {
            let n = self.buffered_in();
            self.run(Some(n));
        }
    }

    fn run(&mut self, partial: Option<usize>) {
        let ic = self.in_channels;
        loop {
            let have = self.input.len() / ic;
            let Some(e) = &mut self.engine else { return };
            let need = e.input_frames_next();
            let take = match partial {
                Some(_) if have == 0 => return,
                Some(n) => n.min(have).min(need),
                None if have < need => return,
                None => need,
            };
            if take < need {
                self.input.resize(need * ic, 0.0);
            }
            let out_max = e.output_frames_max();
            self.scratch.resize(out_max * ic, 0.0);
            let indexing = Indexing::new().partial_len(take);
            let result = match (
                InterleavedSlice::new(&self.input[..need * ic], ic, need),
                InterleavedSlice::new_mut(&mut self.scratch[..], ic, out_max),
            ) {
                (Ok(i), Ok(mut o)) => e.process_into_buffer(&i, &mut o, Some(&indexing)),
                _ => return,
            };
            let Ok((_, made)) = result else {
                // Cannot happen with buffers sized as asked; drop the input
                // rather than loop.
                self.input.clear();
                return;
            };
            if take < need {
                self.input.clear();
            } else {
                self.input.drain(..need * ic);
            }
            let scratch = std::mem::take(&mut self.scratch);
            for frame in scratch[..made.min(out_max) * ic].chunks_exact(ic) {
                self.emit(frame);
            }
            self.scratch = scratch;
            if partial.is_some() {
                return;
            }
        }
    }

    fn emit(&mut self, frame: &[f32]) {
        let oc = self.out_channels;
        self.frame.resize(oc, 0.0);
        map_channels(frame, &mut self.frame[..oc]);
        self.output.extend(self.frame[..oc].iter().copied());
    }

    /// Writes up to `out.len() / out_channels` output frames into `out`
    /// (interleaved) and returns how many it made.
    pub(crate) fn pull(&mut self, out: &mut [f32]) -> usize {
        let oc = self.out_channels;
        let frames = (out.len() / oc).min(self.buffered_out());
        for (o, v) in out[..frames * oc]
            .iter_mut()
            .zip(self.output.drain(..frames * oc))
        {
            *o = v;
        }
        frames
    }

    /// Output frames ready to pull.
    pub(crate) fn ready(&self) -> usize {
        self.buffered_out()
    }

    /// Forgets buffered input and output (a seek).
    pub(crate) fn reset(&mut self) {
        self.input.clear();
        self.output.clear();
        if let Some(e) = &mut self.engine {
            e.reset();
        }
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
        assert_eq!(r.input_needed(4), 4);
        r.push(&input[..10]);
        let mut out = [0f32; 8];
        assert_eq!(r.pull(&mut out), 4);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        r.push(&input[10..]);
        assert_eq!(r.pull(&mut out), 4);
        assert_eq!(out[0], 8.0);
    }

    fn sine(rate: f64, freq: f64, from: usize, n: usize) -> Vec<f32> {
        (from..from + n)
            .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate).sin() as f32 * 0.5)
            .collect()
    }

    #[test]
    fn rates_are_converted_and_keep_pace() {
        let mut r = Resampler::new(44_100, 1, 48_000, 2);
        let (mut fed, mut made) = (0usize, 0usize);
        let mut out = vec![0f32; 480 * 2];
        let mut last = Vec::new();
        for _ in 0..200 {
            let need = r.input_needed(480);
            r.push(&sine(44_100.0, 440.0, fed, need));
            fed += need;
            let n = r.pull(&mut out);
            made += n;
            last = out[..n * 2].to_vec();
        }
        // 48000/44100 output frames per input frame, minus what is still
        // buffered.
        let expect = fed as f64 * 48_000.0 / 44_100.0;
        assert!(
            (made as f64 - expect).abs() < 2_000.0,
            "{fed} in, {made} out"
        );
        // A clean 440 Hz tone: peaks near 0.5, both channels equal.
        let peak = last.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.45..0.55).contains(&peak), "{peak}");
        assert!(last.chunks(2).all(|f| f[0] == f[1]));
    }

    #[test]
    fn the_ratio_can_change_while_running() {
        let mut r = Resampler::variable(1);
        r.set_ratio(0.5);
        r.push(&sine(48_000.0, 440.0, 0, 48_000));
        r.flush();
        let n = r.ready();
        assert!((23_000..=25_100).contains(&n), "{n}");
        r.reset();
        assert_eq!(r.ready(), 0);
        r.set_ratio(2.0);
        r.push(&sine(48_000.0, 440.0, 0, 4_800));
        r.flush();
        assert!((9_000..=10_400).contains(&r.ready()), "{}", r.ready());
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
