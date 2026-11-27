//! `ScriptProcessorNode` (deprecated in the spec, still used): every
//! `bufferSize` frames of input go to the page's `audioprocess` handler on
//! the main thread, whose `outputBuffer` comes back and is played one
//! buffer later. An answer that is late is silence.

use std::any::Any;
use std::collections::VecDeque;

use crate::graph::{ProcessCx, Processor};
use crate::{Event, QUANTUM};

/// Answers queued at most (older ones are dropped).
const MAX_QUEUED: usize = 4;

#[derive(Debug)]
pub(crate) struct ScriptProcessor {
    size: usize,
    out_ch: usize,
    input: Vec<Vec<f32>>,
    filled: usize,
    queue: VecDeque<Vec<Vec<f32>>>,
    current: Option<Vec<Vec<f32>>>,
    read: usize,
}

impl ScriptProcessor {
    pub(crate) fn new(size: usize, in_ch: usize, out_ch: usize) -> ScriptProcessor {
        let size = size.clamp(QUANTUM, 16_384) / QUANTUM * QUANTUM;
        ScriptProcessor {
            size,
            out_ch,
            input: vec![vec![0.0; size]; in_ch],
            filled: 0,
            queue: VecDeque::new(),
            current: None,
            read: 0,
        }
    }

    pub(crate) fn push_output(&mut self, mut output: Vec<Vec<f32>>) {
        output.resize(self.out_ch, Vec::new());
        for c in &mut output {
            c.resize(self.size, 0.0);
        }
        if self.queue.len() >= MAX_QUEUED {
            self.queue.pop_front();
        }
        self.queue.push_back(output);
    }
}

impl Processor for ScriptProcessor {
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool {
        let input = &cx.inputs[0];
        for (c, buf) in self.input.iter_mut().enumerate() {
            let dst = &mut buf[self.filled..self.filled + QUANTUM];
            match input.ch.get(c) {
                Some(src) if !input.silent => dst.copy_from_slice(src),
                _ => dst.fill(0.0),
            }
        }
        self.filled += QUANTUM;
        if self.filled >= self.size {
            self.filled = 0;
            let time =
                (cx.frame + QUANTUM as u64 + self.size as u64) as f64 / f64::from(cx.sample_rate);
            cx.events.push(Event::AudioProcess {
                node: cx.node,
                input: self.input.clone(),
                time,
            });
        }
        let out = &mut cx.outputs[0];
        if self.out_ch == 0 {
            out.make_silent();
            return true;
        }
        out.reset(self.out_ch);
        out.silent = false;
        for i in 0..QUANTUM {
            if self.current.is_none() || self.read >= self.size {
                self.current = self.queue.pop_front();
                self.read = 0;
            }
            if let Some(cur) = &self.current {
                for (c, ch) in cur.iter().enumerate() {
                    out.ch[c][i] = ch[self.read];
                }
                self.read += 1;
            }
        }
        true
    }
    fn as_any(&mut self) -> &mut dyn Any {
        self
    }
}
