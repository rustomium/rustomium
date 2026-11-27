//! Audio buses and channel up/down-mixing (Web Audio §4, "Channel
//! up-mixing and down-mixing").

use crate::QUANTUM;

/// One channel of one render quantum.
pub(crate) type Block = [f32; QUANTUM];

/// The channels of one input or output for one render quantum.
#[derive(Debug, Clone)]
pub(crate) struct Bus {
    /// The channels (at least one).
    pub(crate) ch: Vec<Block>,
    /// Known to be all zeros (an inactive node's output).
    pub(crate) silent: bool,
}

impl Default for Bus {
    fn default() -> Self {
        Bus::silence(1)
    }
}

impl Bus {
    /// `n` channels of silence.
    pub(crate) fn silence(n: usize) -> Bus {
        Bus {
            ch: vec![[0.0; QUANTUM]; n.max(1)],
            silent: true,
        }
    }

    /// The channel count.
    pub(crate) fn channels(&self) -> usize {
        self.ch.len()
    }

    /// Resizes to `n` channels and zeroes them.
    pub(crate) fn reset(&mut self, n: usize) {
        self.ch.resize(n.max(1), [0.0; QUANTUM]);
        for c in &mut self.ch {
            c.fill(0.0);
        }
        self.silent = true;
    }

    /// Makes this a single silent channel.
    pub(crate) fn make_silent(&mut self) {
        self.reset(1);
    }

    /// Copies `other` (same channel count afterwards).
    pub(crate) fn copy_from(&mut self, other: &Bus) {
        self.ch.clear();
        self.ch.extend_from_slice(&other.ch);
        self.silent = other.silent;
    }
}

/// `channelCountMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountMode {
    /// `max`.
    Max,
    /// `clamped-max`.
    ClampedMax,
    /// `explicit`.
    Explicit,
}

/// `channelInterpretation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interpretation {
    /// `speakers`.
    Speakers,
    /// `discrete`.
    Discrete,
}

/// A node's channel configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelConfig {
    /// `channelCount`.
    pub count: usize,
    /// `channelCountMode`.
    pub mode: CountMode,
    /// `channelInterpretation`.
    pub interp: Interpretation,
}

impl ChannelConfig {
    /// A configuration.
    pub const fn new(count: usize, mode: CountMode, interp: Interpretation) -> ChannelConfig {
        ChannelConfig {
            count,
            mode,
            interp,
        }
    }

    /// `computedNumberOfChannels` for inputs whose largest connection has
    /// `max_in` channels.
    pub fn computed(&self, max_in: usize) -> usize {
        match self.mode {
            CountMode::Max => max_in,
            CountMode::ClampedMax => max_in.min(self.count),
            CountMode::Explicit => self.count,
        }
        .max(1)
    }
}

const SQRT_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Adds `src` into `dst` (whose channel count is the computed one),
/// up- or down-mixing with the rules of `interp`.
pub(crate) fn mix_into(dst: &mut Bus, src: &Bus, interp: Interpretation) {
    if src.silent {
        return;
    }
    dst.silent = false;
    let (n_in, n_out) = (src.channels(), dst.channels());
    let add = |d: &mut Block, s: &Block, g: f32| {
        for i in 0..QUANTUM {
            d[i] += s[i] * g;
        }
    };
    if n_in == n_out {
        for (d, s) in dst.ch.iter_mut().zip(&src.ch) {
            add(d, s, 1.0);
        }
        return;
    }
    if interp == Interpretation::Speakers {
        let s = &src.ch;
        let d = &mut dst.ch;
        match (n_in, n_out) {
            // Up-mixing.
            (1, 2) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[1], &s[0], 1.0);
                return;
            }
            (1, 4) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[1], &s[0], 1.0);
                return;
            }
            (1, 6) => {
                add(&mut d[2], &s[0], 1.0);
                return;
            }
            (2, 4) | (2, 6) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[1], &s[1], 1.0);
                return;
            }
            (4, 6) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[1], &s[1], 1.0);
                add(&mut d[4], &s[2], 1.0);
                add(&mut d[5], &s[3], 1.0);
                return;
            }
            // Down-mixing.
            (2, 1) => {
                add(&mut d[0], &s[0], 0.5);
                add(&mut d[0], &s[1], 0.5);
                return;
            }
            (4, 1) => {
                for c in s.iter().take(4) {
                    add(&mut d[0], c, 0.25);
                }
                return;
            }
            (6, 1) => {
                add(&mut d[0], &s[0], SQRT_HALF);
                add(&mut d[0], &s[1], SQRT_HALF);
                add(&mut d[0], &s[2], 1.0);
                add(&mut d[0], &s[4], 0.5);
                add(&mut d[0], &s[5], 0.5);
                return;
            }
            (4, 2) => {
                add(&mut d[0], &s[0], 0.5);
                add(&mut d[0], &s[2], 0.5);
                add(&mut d[1], &s[1], 0.5);
                add(&mut d[1], &s[3], 0.5);
                return;
            }
            (6, 2) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[0], &s[2], SQRT_HALF);
                add(&mut d[0], &s[4], SQRT_HALF);
                add(&mut d[1], &s[1], 1.0);
                add(&mut d[1], &s[2], SQRT_HALF);
                add(&mut d[1], &s[5], SQRT_HALF);
                return;
            }
            (6, 4) => {
                add(&mut d[0], &s[0], 1.0);
                add(&mut d[0], &s[2], SQRT_HALF);
                add(&mut d[1], &s[1], 1.0);
                add(&mut d[1], &s[2], SQRT_HALF);
                add(&mut d[2], &s[4], 1.0);
                add(&mut d[3], &s[5], 1.0);
                return;
            }
            _ => {}
        }
    }
    // Discrete (and speaker layouts without rules): channel by channel,
    // extra input channels dropped, missing ones silent.
    for (d, s) in dst.ch.iter_mut().zip(&src.ch) {
        add(d, s, 1.0);
    }
}

/// Down-mixes `src` to mono (speakers rules) into `out`.
pub(crate) fn mono(src: &Bus, out: &mut Block) {
    out.fill(0.0);
    let mut b = Bus::silence(1);
    mix_into(&mut b, src, Interpretation::Speakers);
    out.copy_from_slice(&b.ch[0]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus(values: &[f32]) -> Bus {
        Bus {
            ch: values.iter().map(|v| [*v; QUANTUM]).collect(),
            silent: false,
        }
    }

    #[test]
    fn speaker_rules() {
        let mut d = Bus::silence(2);
        d.reset(2);
        mix_into(&mut d, &bus(&[1.0]), Interpretation::Speakers);
        assert_eq!((d.ch[0][0], d.ch[1][0]), (1.0, 1.0));
        let mut d = Bus::silence(1);
        mix_into(&mut d, &bus(&[1.0, 0.5]), Interpretation::Speakers);
        assert_eq!(d.ch[0][0], 0.75);
        let mut d = Bus::silence(2);
        d.reset(2);
        mix_into(
            &mut d,
            &bus(&[1.0, 2.0, 1.0, 0.0, 1.0, 1.0]),
            Interpretation::Speakers,
        );
        assert!((d.ch[0][0] - (1.0 + 2.0 * SQRT_HALF)).abs() < 1e-6);
        let mut d = Bus::silence(2);
        d.reset(2);
        mix_into(&mut d, &bus(&[1.0]), Interpretation::Discrete);
        assert_eq!((d.ch[0][0], d.ch[1][0]), (1.0, 0.0));
    }
}
