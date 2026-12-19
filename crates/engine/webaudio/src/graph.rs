//! The rendering graph (Web Audio §2.4, "Rendering an audio graph"):
//! nodes, connections, AudioParams and one render quantum at a time.
//!
//! Every node is processed once per quantum, in an order where each node
//! comes after the nodes feeding its inputs and its AudioParams. Cycles
//! are allowed only through a `DelayNode`: such a delay reads its output
//! from its history before the cycle runs (its delay is then at least one
//! quantum) and takes its input after everything else. The nodes of a
//! cycle without a delay output silence.
//!
//! A node is removed once its JavaScript object is gone, it stopped
//! producing sound (a source ended, an effect's tail ran out) and
//! nothing is connected to it any more.

use std::any::Any;

use crate::mix::{Bus, ChannelConfig, Interpretation, mix_into};
use crate::param::Param;
use crate::{Event, QUANTUM};

/// A node of a context (an index; reused only after the node was removed,
/// which requires its JavaScript object to be gone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

/// An AudioParam of a context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ParamId(pub u32);

/// The first id of the listener's nine params.
pub const LISTENER_BASE: u32 = u32::MAX - 15;

fn listener_index(id: ParamId) -> Option<usize> {
    (id.0 >= LISTENER_BASE)
        .then(|| (id.0 - LISTENER_BASE) as usize)
        .filter(|i| *i < 9)
}

/// What a processor sees of one render quantum.
pub(crate) struct ProcessCx<'a> {
    /// The mixed inputs (one bus per input).
    pub(crate) inputs: &'a [Bus],
    /// The outputs to fill (one bus per output; their channel count is
    /// the processor's to set).
    pub(crate) outputs: &'a mut [Bus],
    /// The node's own AudioParams, computed for this quantum.
    pub(crate) params: Vec<&'a Param>,
    /// The listener's AudioParams (for panners).
    pub(crate) listener: &'a [Param],
    /// The first frame of the quantum.
    pub(crate) frame: u64,
    /// The context's sample rate.
    pub(crate) sample_rate: f32,
    /// Events for the control thread.
    pub(crate) events: &'a mut Vec<Event>,
    /// This node.
    pub(crate) node: NodeId,
}

impl ProcessCx<'_> {
    /// The node's `i`-th AudioParam.
    pub(crate) fn param(&self, i: usize) -> &Param {
        self.params[i]
    }
}

/// The rendering half of a node.
pub(crate) trait Processor: Send {
    /// Renders one quantum. Returns whether the node is still producing
    /// sound (a playing source, an effect with input or a tail).
    fn process(&mut self, cx: &mut ProcessCx<'_>) -> bool;

    /// The control thread's access to the concrete type.
    fn as_any(&mut self) -> &mut dyn Any;

    /// A `DelayNode` (may break a cycle).
    fn is_delay(&self) -> bool {
        false
    }

    /// For a delay breaking a cycle: called before the cycle runs
    /// (`process` then only takes the input, after everything else).
    fn set_in_cycle(&mut self, _in_cycle: bool) {}

    /// For a delay in a cycle: produces its output (from its history).
    fn read_phase(&mut self, _cx: &mut ProcessCx<'_>) {}

    /// The node was added to the graph with this id.
    fn attached(&mut self, _node: NodeId) {}

    /// Whether [`Processor::quantum_end`] should be called.
    fn wants_quantum_end(&self) -> bool {
        false
    }

    /// The render quantum ended (every node ran).
    fn quantum_end(&mut self) {}
}

/// A node in the graph.
pub(crate) struct NodeSlot {
    pub(crate) proc: Box<dyn Processor>,
    /// Per input: the outputs connected to it.
    pub(crate) inputs: Vec<Vec<(NodeId, usize)>>,
    pub(crate) n_outputs: usize,
    pub(crate) config: ChannelConfig,
    pub(crate) params: Vec<ParamId>,
    /// Its JavaScript object exists.
    pub(crate) alive: bool,
    /// The last quantum produced sound.
    pub(crate) active: bool,
    in_bufs: Vec<Bus>,
}

pub(crate) struct ParamSlot {
    pub(crate) param: Param,
    pub(crate) inputs: Vec<(NodeId, usize)>,
}

/// A graph and its render state.
pub(crate) struct Graph {
    nodes: Vec<Option<NodeSlot>>,
    outs: Vec<Vec<Bus>>,
    params: Vec<Option<ParamSlot>>,
    free_nodes: Vec<u32>,
    free_params: Vec<u32>,
    order: Vec<u32>,
    /// Delays breaking a cycle.
    breakers: Vec<u32>,
    muted: Vec<bool>,
    dirty: bool,
    pub(crate) sample_rate: f32,
    /// The next quantum's first frame.
    pub(crate) frame: u64,
    pub(crate) destination: NodeId,
    /// The listener's nine params (position, forward, up).
    pub(crate) listener: Vec<Param>,
    pub(crate) events: Vec<Event>,
    /// Inputs mixed into the listener's params (rare; from the previous
    /// quantum).
    listener_inputs: Vec<Vec<(NodeId, usize)>>,
    /// Nodes told when a quantum ends ([`Processor::wants_quantum_end`]).
    quantum_ends: Vec<u32>,
}

impl std::fmt::Debug for Graph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Graph")
            .field("nodes", &self.node_count())
            .field("frame", &self.frame)
            .finish_non_exhaustive()
    }
}

impl Graph {
    pub(crate) fn new(sample_rate: f32) -> Graph {
        let listener = (0..9)
            .map(|i| {
                let default = match i {
                    5 => -1.0, // forwardZ
                    7 => 1.0,  // upY
                    _ => 0.0,
                };
                Param::new(default, f32::MIN, f32::MAX, crate::param::Rate::A)
            })
            .collect();
        Graph {
            nodes: Vec::new(),
            outs: Vec::new(),
            params: Vec::new(),
            free_nodes: Vec::new(),
            free_params: Vec::new(),
            order: Vec::new(),
            breakers: Vec::new(),
            muted: Vec::new(),
            dirty: true,
            sample_rate,
            frame: 0,
            destination: NodeId(0),
            listener,
            events: Vec::new(),
            listener_inputs: vec![Vec::new(); 9],
            quantum_ends: Vec::new(),
        }
    }

    pub(crate) fn node_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.is_some()).count()
    }

    /// Adds a node; returns its id and its params' ids.
    pub(crate) fn add_node(
        &mut self,
        proc: Box<dyn Processor>,
        n_inputs: usize,
        n_outputs: usize,
        config: ChannelConfig,
        params: Vec<Param>,
    ) -> (NodeId, Vec<ParamId>) {
        let mut proc = proc;
        let ids: Vec<ParamId> = params
            .into_iter()
            .map(|p| {
                let slot = ParamSlot {
                    param: p,
                    inputs: Vec::new(),
                };
                match self.free_params.pop() {
                    Some(i) => {
                        self.params[i as usize] = Some(slot);
                        ParamId(i)
                    }
                    None => {
                        self.params.push(Some(slot));
                        ParamId(self.params.len() as u32 - 1)
                    }
                }
            })
            .collect();
        let next = self
            .free_nodes
            .last()
            .copied()
            .unwrap_or(self.nodes.len() as u32);
        proc.attached(NodeId(next));
        if proc.wants_quantum_end() {
            self.quantum_ends.push(next);
        }
        let slot = NodeSlot {
            proc,
            inputs: vec![Vec::new(); n_inputs],
            n_outputs,
            config,
            params: ids.clone(),
            alive: true,
            active: false,
            in_bufs: vec![Bus::silence(1); n_inputs],
        };
        let id = match self.free_nodes.pop() {
            Some(i) => {
                self.nodes[i as usize] = Some(slot);
                self.outs[i as usize] = vec![Bus::silence(1); n_outputs];
                i
            }
            None => {
                self.nodes.push(Some(slot));
                self.outs.push(vec![Bus::silence(1); n_outputs]);
                self.nodes.len() as u32 - 1
            }
        };
        self.dirty = true;
        (NodeId(id), ids)
    }

    pub(crate) fn node(&self, id: NodeId) -> Option<&NodeSlot> {
        self.nodes.get(id.0 as usize)?.as_ref()
    }

    pub(crate) fn node_mut(&mut self, id: NodeId) -> Option<&mut NodeSlot> {
        self.nodes.get_mut(id.0 as usize)?.as_mut()
    }

    /// The concrete processor of `id`.
    pub(crate) fn proc<T: 'static>(&mut self, id: NodeId) -> Option<&mut T> {
        self.node_mut(id)?.proc.as_any().downcast_mut::<T>()
    }

    pub(crate) fn param(&self, id: ParamId) -> Option<&Param> {
        if let Some(i) = listener_index(id) {
            return self.listener.get(i);
        }
        Some(&self.params.get(id.0 as usize)?.as_ref()?.param)
    }

    pub(crate) fn param_mut(&mut self, id: ParamId) -> Option<&mut Param> {
        if let Some(i) = listener_index(id) {
            return self.listener.get_mut(i);
        }
        Some(&mut self.params.get_mut(id.0 as usize)?.as_mut()?.param)
    }

    pub(crate) fn connect(
        &mut self,
        src: NodeId,
        output: usize,
        dst: NodeId,
        input: usize,
    ) -> bool {
        if self.node(src).is_none_or(|n| output >= n.n_outputs) {
            return false;
        }
        let Some(d) = self.node_mut(dst) else {
            return false;
        };
        let Some(list) = d.inputs.get_mut(input) else {
            return false;
        };
        if !list.contains(&(src, output)) {
            list.push((src, output));
            self.dirty = true;
        }
        true
    }

    pub(crate) fn connect_param(&mut self, src: NodeId, output: usize, param: ParamId) -> bool {
        if self.node(src).is_none_or(|n| output >= n.n_outputs) {
            return false;
        }
        if let Some(i) = listener_index(param) {
            return self.connect_listener(src, output, i);
        }
        let Some(p) = self
            .params
            .get_mut(param.0 as usize)
            .and_then(Option::as_mut)
        else {
            return false;
        };
        if !p.inputs.contains(&(src, output)) {
            p.inputs.push((src, output));
            self.dirty = true;
        }
        true
    }

    fn connect_listener(&mut self, src: NodeId, output: usize, i: usize) -> bool {
        match self.listener_inputs.get_mut(i) {
            Some(l) => {
                if !l.contains(&(src, output)) {
                    l.push((src, output));
                }
                true
            }
            None => false,
        }
    }

    /// Removes connections from `src` matching the filters (`None`: any).
    /// Returns how many were removed.
    pub(crate) fn disconnect(
        &mut self,
        src: NodeId,
        output: Option<usize>,
        dst: Option<NodeId>,
        input: Option<usize>,
        params: bool,
        param: Option<ParamId>,
    ) -> usize {
        let mut removed = 0;
        let matches = |e: &(NodeId, usize)| e.0 == src && output.is_none_or(|o| o == e.1);
        if !params {
            for (i, n) in self.nodes.iter_mut().enumerate() {
                let Some(n) = n else { continue };
                if dst.is_some_and(|d| d.0 as usize != i) {
                    continue;
                }
                for (k, list) in n.inputs.iter_mut().enumerate() {
                    if input.is_some_and(|x| x != k) {
                        continue;
                    }
                    let before = list.len();
                    list.retain(|e| !matches(e));
                    removed += before - list.len();
                }
            }
        }
        if params || (dst.is_none() && input.is_none()) {
            for (i, p) in self.params.iter_mut().enumerate() {
                let Some(p) = p else { continue };
                if param.is_some_and(|x| x.0 as usize != i) {
                    continue;
                }
                let before = p.inputs.len();
                p.inputs.retain(|e| !matches(e));
                removed += before - p.inputs.len();
            }
            for (i, l) in self.listener_inputs.iter_mut().enumerate() {
                if param.is_none_or(|p| listener_index(p) == Some(i)) {
                    let before = l.len();
                    l.retain(|e| !matches(e));
                    removed += before - l.len();
                }
            }
        }
        if removed > 0 {
            self.dirty = true;
        }
        removed
    }

    /// Whether `src`'s output `output` (any if `None`) is connected to
    /// `dst` (input `input`, any if `None`).
    pub(crate) fn is_connected(
        &self,
        src: NodeId,
        output: Option<usize>,
        dst: NodeId,
        input: Option<usize>,
    ) -> bool {
        self.node(dst).is_some_and(|n| {
            n.inputs.iter().enumerate().any(|(k, list)| {
                input.is_none_or(|i| i == k)
                    && list
                        .iter()
                        .any(|e| e.0 == src && output.is_none_or(|o| o == e.1))
            })
        })
    }

    pub(crate) fn is_connected_param(
        &self,
        src: NodeId,
        output: Option<usize>,
        param: ParamId,
    ) -> bool {
        if let Some(i) = listener_index(param) {
            return self.listener_inputs[i]
                .iter()
                .any(|e| e.0 == src && output.is_none_or(|o| o == e.1));
        }
        self.params
            .get(param.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|p| {
                p.inputs
                    .iter()
                    .any(|e| e.0 == src && output.is_none_or(|o| o == e.1))
            })
    }

    /// The JavaScript object of `id` is gone.
    pub(crate) fn release(&mut self, id: NodeId) {
        if let Some(n) = self.node_mut(id) {
            n.alive = false;
        }
    }

    /// Dependencies of node `i` (nodes feeding it and its params).
    fn deps(&self, i: usize, out: &mut Vec<u32>) {
        out.clear();
        let Some(n) = &self.nodes[i] else { return };
        // A delay breaking a cycle runs before (read) and after (write)
        // everything else, a muted node not at all: neither waits for
        // anything (which also ends the cycle search).
        if self.breakers.contains(&(i as u32)) || self.muted[i] {
            return;
        }
        for list in &n.inputs {
            out.extend(list.iter().map(|e| e.0.0));
        }
        for p in &n.params {
            if let Some(Some(p)) = self.params.get(p.0 as usize) {
                out.extend(p.inputs.iter().map(|e| e.0.0));
            }
        }
        out.retain(|d| self.nodes.get(*d as usize).is_some_and(Option::is_some));
    }

    /// Tarjan's strongly connected components (iterative); components in
    /// dependency order (a component after everything it depends on).
    fn components(&self) -> Vec<Vec<u32>> {
        let n = self.nodes.len();
        let mut index = vec![u32::MAX; n];
        let mut low = vec![0u32; n];
        let mut on_stack = vec![false; n];
        let mut stack: Vec<u32> = Vec::new();
        let mut next = 0u32;
        let mut out = Vec::new();
        let mut deps_of: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut buf = Vec::new();
        for (i, d) in deps_of.iter_mut().enumerate() {
            self.deps(i, &mut buf);
            d.extend_from_slice(&buf);
        }
        for root in 0..n {
            if self.nodes[root].is_none() || index[root] != u32::MAX {
                continue;
            }
            // (node, next dependency to visit)
            let mut work: Vec<(u32, usize)> = vec![(root as u32, 0)];
            index[root] = next;
            low[root] = next;
            next += 1;
            stack.push(root as u32);
            on_stack[root] = true;
            while let Some(&mut (v, ref mut k)) = work.last_mut() {
                let vu = v as usize;
                if let Some(&w) = deps_of[vu].get(*k) {
                    *k += 1;
                    let wu = w as usize;
                    if index[wu] == u32::MAX {
                        index[wu] = next;
                        low[wu] = next;
                        next += 1;
                        stack.push(w);
                        on_stack[wu] = true;
                        work.push((w, 0));
                    } else if on_stack[wu] {
                        low[vu] = low[vu].min(index[wu]);
                    }
                    continue;
                }
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    let pu = parent as usize;
                    low[pu] = low[pu].min(low[vu]);
                }
                if low[vu] == index[vu] {
                    let mut comp = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w as usize] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let cyclic = comp.len() > 1 || deps_of[vu].contains(&v);
                    out.push((cyclic, comp));
                }
            }
        }
        // Components with a cycle are returned as such; others singly.
        out.into_iter()
            .map(|(cyclic, mut c)| {
                if cyclic {
                    c.insert(0, u32::MAX);
                }
                c
            })
            .collect()
    }

    /// Recomputes the processing order after a change.
    fn sort(&mut self) {
        self.breakers.clear();
        self.muted = vec![false; self.nodes.len()];
        loop {
            let comps = self.components();
            let mut changed = false;
            for c in comps.iter().filter(|c| c.first() == Some(&u32::MAX)) {
                let members = &c[1..];
                let delays: Vec<u32> = members
                    .iter()
                    .copied()
                    .filter(|&m| {
                        !self.breakers.contains(&m)
                            && self.nodes[m as usize]
                                .as_ref()
                                .is_some_and(|n| n.proc.is_delay())
                    })
                    .collect();
                if delays.is_empty() {
                    for &m in members {
                        self.muted[m as usize] = true;
                    }
                } else {
                    self.breakers.extend(delays);
                }
                changed = true;
            }
            if !changed {
                self.order = comps
                    .into_iter()
                    .flatten()
                    .filter(|&v| v != u32::MAX)
                    .collect();
                break;
            }
        }
        for (i, n) in self.nodes.iter_mut().enumerate() {
            if let Some(n) = n {
                n.proc.set_in_cycle(self.breakers.contains(&(i as u32)));
            }
        }
        self.dirty = false;
    }

    /// Mixes node `slot`'s inputs into its input buses.
    fn mix_inputs(outs: &[Vec<Bus>], slot: &mut NodeSlot) {
        for (k, list) in slot.inputs.iter().enumerate() {
            let mut max_in = 0;
            for &(src, o) in list {
                if let Some(b) = outs.get(src.0 as usize).and_then(|v| v.get(o))
                    && !b.silent
                {
                    max_in = max_in.max(b.channels());
                }
            }
            let bus = &mut slot.in_bufs[k];
            if max_in == 0 {
                bus.make_silent();
                continue;
            }
            let n = slot.config.computed(max_in);
            bus.reset(n);
            for &(src, o) in list {
                if let Some(b) = outs.get(src.0 as usize).and_then(|v| v.get(o)) {
                    mix_into(bus, b, slot.config.interp);
                }
            }
        }
    }

    fn compute_param(
        params: &mut [Option<ParamSlot>],
        outs: &[Vec<Bus>],
        id: ParamId,
        frame: u64,
        sr: f64,
    ) {
        let Some(Some(slot)) = params.get_mut(id.0 as usize) else {
            return;
        };
        slot.param.compute(frame, sr);
        add_param_inputs(&mut slot.param, &slot.inputs, outs);
        slot.param.finish();
    }

    /// Renders one quantum; returns the destination's output.
    pub(crate) fn render(&mut self) -> &Bus {
        if self.dirty {
            self.sort();
        }
        let sr = f64::from(self.sample_rate);
        let frame = self.frame;
        for (i, p) in self.listener.iter_mut().enumerate() {
            p.compute(frame, sr);
            add_param_inputs(p, &self.listener_inputs[i], &self.outs);
            p.finish();
        }
        let order = std::mem::take(&mut self.order);
        // Delays in cycles produce their output first.
        for &b in &self.breakers.clone() {
            self.run_node(b, true);
        }
        for &id in &order {
            if self.breakers.contains(&id) {
                continue;
            }
            self.run_node(id, false);
        }
        for &b in &self.breakers.clone() {
            self.run_node(b, false);
        }
        self.order = order;
        self.frame += QUANTUM as u64;
        for &i in &self.quantum_ends {
            if let Some(Some(n)) = self.nodes.get_mut(i as usize) {
                n.proc.quantum_end();
            }
        }
        self.sweep();
        &self.outs[self.destination.0 as usize][0]
    }

    fn run_node(&mut self, id: u32, read_phase: bool) {
        let i = id as usize;
        let Some(mut slot) = self.nodes[i].take() else {
            return;
        };
        let mut outs = std::mem::take(&mut self.outs[i]);
        outs.resize_with(slot.n_outputs, Bus::default);
        if self.muted.get(i).copied().unwrap_or(false) {
            for o in &mut outs {
                o.make_silent();
            }
            self.outs[i] = outs;
            self.nodes[i] = Some(slot);
            return;
        }
        let sr = f64::from(self.sample_rate);
        if !read_phase {
            Self::mix_inputs(&self.outs, &mut slot);
        }
        for &p in &slot.params {
            Self::compute_param(&mut self.params, &self.outs, p, self.frame, sr);
        }
        let params: Vec<&Param> = slot
            .params
            .iter()
            .filter_map(|p| self.params.get(p.0 as usize)?.as_ref().map(|s| &s.param))
            .collect();
        let mut cx = ProcessCx {
            inputs: &slot.in_bufs,
            outputs: &mut outs,
            params,
            listener: &self.listener,
            frame: self.frame,
            sample_rate: self.sample_rate,
            events: &mut self.events,
            node: NodeId(id),
        };
        if read_phase {
            // A delay in a cycle: its params' inputs are those of the
            // previous quantum here.
            slot.proc.read_phase(&mut cx);
        } else {
            slot.active = slot.proc.process(&mut cx);
        }
        self.outs[i] = outs;
        self.nodes[i] = Some(slot);
    }

    /// Removes nodes nothing needs any more.
    fn sweep(&mut self) {
        let mut gone = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            let Some(n) = n else { continue };
            if i == self.destination.0 as usize || n.alive || n.active {
                continue;
            }
            let fed = n.inputs.iter().any(|l| !l.is_empty())
                || n.params.iter().any(|p| {
                    self.params
                        .get(p.0 as usize)
                        .and_then(Option::as_ref)
                        .is_some_and(|s| !s.inputs.is_empty())
                });
            if !fed {
                gone.push(i as u32);
            }
        }
        for i in gone {
            self.remove(NodeId(i));
        }
    }

    fn remove(&mut self, id: NodeId) {
        let i = id.0 as usize;
        let Some(slot) = self.nodes[i].take() else {
            return;
        };
        self.quantum_ends.retain(|&n| n != id.0);
        for p in &slot.params {
            if let Some(s) = self.params.get_mut(p.0 as usize) {
                *s = None;
                self.free_params.push(p.0);
            }
        }
        for n in self.nodes.iter_mut().flatten() {
            for l in &mut n.inputs {
                l.retain(|e| e.0 != id);
            }
        }
        for p in self.params.iter_mut().flatten() {
            p.inputs.retain(|e| e.0 != id);
        }
        for l in &mut self.listener_inputs {
            l.retain(|e| e.0 != id);
        }
        self.outs[i] = Vec::new();
        self.free_nodes.push(id.0);
        self.dirty = true;
    }
}

/// Adds the audio connected to a param (down-mixed to mono) to its
/// computed values (a k-rate param takes the first sample).
fn add_param_inputs(p: &mut Param, inputs: &[(NodeId, usize)], outs: &[Vec<Bus>]) {
    let mut any = false;
    let mut sum = [0f32; QUANTUM];
    for &(src, o) in inputs {
        if let Some(b) = outs.get(src.0 as usize).and_then(|v| v.get(o))
            && !b.silent
        {
            let mut mono = Bus::silence(1);
            mix_into(&mut mono, b, Interpretation::Speakers);
            for (s, v) in sum.iter_mut().zip(&mono.ch[0]) {
                *s += v;
            }
            any = true;
        }
    }
    if !any {
        return;
    }
    if p.rate == crate::param::Rate::K {
        p.values[0] += sum[0];
        return;
    }
    if p.len == 1 {
        let v = p.values[0];
        p.values.fill(v);
        p.len = QUANTUM;
    }
    for (v, s) in p.values.iter_mut().zip(&sum) {
        *v += s;
    }
}
