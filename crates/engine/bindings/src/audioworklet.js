// AudioWorkletGlobalScope (see audioworklet.rs): registerProcessor,
// AudioWorkletProcessor, the scope's attributes, and the hooks the render
// bridge calls: processor construction (`awCreate`), one render quantum
// (`awRender`), removal (`awRemove`) and the scope's port (`awInit`).
//
// Spec: https://webaudio.github.io/web-audio-api/#AudioWorkletGlobalScope
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const fail = (msg, name) => new DOMException(msg, name);
  const clone = G.__rustomiumClone;
  const QUANTUM = 128;
  const MAX_FLOAT = 3.4028234663852886e38;

  // name → { ctor, names (the AudioParam names, in order) }
  const registry = new Map();
  // node → { proc, failed, layout, inputs, outputs, params, flatIn, flatOut }
  const procs = new Map();
  // The pending processor construction data (the processor's port).
  let pending = null;
  let scopePort = null;

  const where = "Failed to execute 'registerProcessor' on 'AudioWorkletGlobalScope'";
  const isConstructor = (f) => {
    if (typeof f !== 'function') return false;
    try {
      Reflect.construct(String, [], f);
      return true;
    } catch (e) {
      return false;
    }
  };
  const restrictedFloat = (v, member) => {
    const n = Math.fround(Number(v));
    if (!Number.isFinite(n)) throw new TypeError(`${where}: Failed to read the '${member}' property from 'AudioParamDescriptor': The provided float value is non-finite.`);
    return n;
  };

  // https://webaudio.github.io/web-audio-api/#dom-audioworkletglobalscope-registerprocessor
  function registerProcessor(name, processorCtor) {
    if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
    name = String(name);
    if (typeof processorCtor !== 'function') throw new TypeError(`${where}: The provided callback is not a function.`);
    if (name === '') throw fail(`${where}: The processor name cannot be empty.`, 'NotSupportedError');
    if (registry.has(name)) throw fail(`${where}: An AudioWorkletProcessor with name:"${name}" is already registered.`, 'NotSupportedError');
    if (!isConstructor(processorCtor)) throw new TypeError(`${where}: The provided class definition of "${name}" AudioWorkletProcessor is not a constructor.`);
    const proto = processorCtor.prototype;
    if (proto === null || (typeof proto !== 'object' && typeof proto !== 'function')) {
      throw new TypeError(`${where}: The 'prototype' of the "${name}" AudioWorkletProcessor is not an object.`);
    }
    const value = processorCtor.parameterDescriptors;
    const descriptors = [];
    if (value !== undefined) {
      if (value === null || (typeof value !== 'object' && typeof value !== 'function') || typeof value[Symbol.iterator] !== 'function') {
        throw new TypeError(`${where}: The 'parameterDescriptors' of "${name}" cannot be converted to a sequence.`);
      }
      for (const d of value) {
        if (d !== undefined && d !== null && typeof d !== 'object' && typeof d !== 'function') {
          throw new TypeError(`${where}: An element of 'parameterDescriptors' is not of type 'AudioParamDescriptor'.`);
        }
        const o = d || {};
        // Members in lexicographic order.
        const rate = o.automationRate === undefined ? 'a-rate' : String(o.automationRate);
        if (rate !== 'a-rate' && rate !== 'k-rate') throw new TypeError(`${where}: The provided value '${rate}' is not a valid enum value of type AutomationRate.`);
        const dflt = o.defaultValue === undefined ? 0 : restrictedFloat(o.defaultValue, 'defaultValue');
        const max = o.maxValue === undefined ? MAX_FLOAT : restrictedFloat(o.maxValue, 'maxValue');
        const min = o.minValue === undefined ? -MAX_FLOAT : restrictedFloat(o.minValue, 'minValue');
        if (o.name === undefined) throw new TypeError(`${where}: Failed to read the 'name' property from 'AudioParamDescriptor': Required member is undefined.`);
        descriptors.push([String(o.name), dflt, min, max, rate === 'k-rate']);
      }
    }
    const seen = new Set();
    for (const d of descriptors) {
      if (seen.has(d[0])) throw fail(`${where}: Duplicated parameter name "${d[0]}".`, 'NotSupportedError');
      seen.add(d[0]);
      if (d[1] < d[2] || d[1] > d[3]) {
        throw fail(`${where}: The default value of "${d[0]}" (${d[1]}) is outside the range [${d[2]}, ${d[3]}].`, 'InvalidStateError');
      }
    }
    registry.set(name, { ctor: processorCtor, names: descriptors.map((d) => d[0]) });
    N.register(name, descriptors);
  }

  // https://webaudio.github.io/web-audio-api/#AudioWorkletProcessor
  const PORTS = new WeakMap();
  class AudioWorkletProcessor {
    constructor() {
      if (!pending) {
        throw new TypeError("Failed to construct 'AudioWorkletProcessor': Illegal invocation (not constructed by an AudioWorkletNode).");
      }
      const p = pending;
      pending = null;
      PORTS.set(this, p.port);
    }
    get port() {
      const p = PORTS.get(this);
      if (!p) throw new TypeError('Illegal invocation');
      return p;
    }
  }
  def(AudioWorkletProcessor.prototype, 'port', Object.getOwnPropertyDescriptor(AudioWorkletProcessor.prototype, 'port'));
  Object.defineProperty(AudioWorkletProcessor.prototype, Symbol.toStringTag, { value: 'AudioWorkletProcessor', configurable: true });

  const P = Object.getPrototypeOf(G);
  def(P, 'registerProcessor', { value: registerProcessor, writable: true });
  def(P, 'currentFrame', { get() { return N.frame(); } });
  def(P, 'currentTime', { get() { return N.frame() / N.rate(); } });
  def(P, 'sampleRate', { get() { return N.rate(); } });
  def(P, 'renderQuantumSize', { get() { return QUANTUM; } });
  def(P, 'port', { get() { return scopePort; } });
  Object.defineProperty(G, 'AudioWorkletProcessor', { value: AudioWorkletProcessor, writable: true, configurable: true });

  // Reports an exception thrown by page code in the scope.
  function report(e) {
    try {
      const msg = e && typeof e === 'object' && 'stack' in e && e.stack ? String(e.stack) : String(e);
      console.error('Uncaught ' + msg);
    } catch (x) { /* nothing to report with */ }
  }

  // Messages from the scope keep a page on virtual time waiting for more.
  if (G.MessagePort) {
    const post = G.MessagePort.prototype.postMessage;
    Object.defineProperty(G.MessagePort.prototype, 'postMessage', {
      value: function postMessage(message) {
        const r = Reflect.apply(post, this, arguments);
        N.activity();
        return r;
      },
      writable: true, enumerable: true, configurable: true,
    });
  }

  N.setHook('awInit', function awInit(ids) {
    if (ids && ids.length) scopePort = clone.port(ids[ids.length - 1]);
  });

  // https://webaudio.github.io/web-audio-api/#instantiation-of-AudioWorkletProcessor
  N.setHook('awCreate', function awCreate(node, name, record, ids) {
    const def = registry.get(name);
    const portId = ids[ids.length - 1];
    const port = clone.port(portId);
    if (!def) {
      procs.set(node, { failed: true });
      N.failed(node, new TypeError(`No processor named "${name}".`));
      return;
    }
    let options;
    try {
      options = clone.deserialize(record, Array.prototype.slice.call(ids, 0, -1));
    } catch (e) {
      N.failed(node, e);
      report(e);
      procs.set(node, { failed: true });
      return;
    }
    pending = { port };
    let proc;
    try {
      proc = Reflect.construct(def.ctor, [options]);
    } catch (e) {
      pending = null;
      N.failed(node, e);
      report(e);
      procs.set(node, { failed: true });
      return;
    }
    pending = null;
    procs.set(node, { proc, names: def.names, failed: false, layout: null });
  });

  N.setHook('awRemove', function awRemove(node) {
    procs.delete(node);
  });

  const frozen = (list) => Object.freeze(list);

  // (Re)creates the arrays process() gets for this layout.
  function build(st, L) {
    let i = 0;
    const inputs = [], outputs = [], flatIn = [], flatOut = [];
    const nIn = L[i++];
    for (let k = 0; k < nIn; k++) {
      const n = L[i++];
      const chans = [];
      for (let c = 0; c < n; c++) { const a = new Float32Array(QUANTUM); chans.push(a); flatIn.push(a); }
      inputs.push(frozen(chans));
    }
    const nOut = L[i++];
    for (let k = 0; k < nOut; k++) {
      const n = L[i++];
      const chans = [];
      for (let c = 0; c < n; c++) { const a = new Float32Array(QUANTUM); chans.push(a); flatOut.push(a); }
      outputs.push(frozen(chans));
    }
    const nParams = L[i++];
    const params = {};
    const lengths = [];
    for (let k = 0; k < nParams; k++) {
      const n = L[i++];
      lengths.push(n);
      // Assigned (not defined): an inherited setter-less accessor of the
      // same name wins, and its value is checked below like any other.
      if (k < st.names.length) params[st.names[k]] = new Float32Array(n);
    }
    st.layout = L;
    st.inputs = frozen(inputs);
    st.outputs = frozen(outputs);
    st.params = Object.freeze(params);
    st.lengths = lengths;
    st.flatIn = flatIn;
    st.flatOut = flatOut;
    paramArrays(st);
  }

  // The parameter value arrays process() will see: a Float32Array of the
  // quantum's length (1 or 128) for each parameter, or the processor
  // fails.
  function paramArrays(st) {
    const list = [];
    for (let k = 0; k < st.lengths.length && k < st.names.length; k++) {
      const a = st.params[st.names[k]];
      if (!(a instanceof Float32Array) || a.length !== st.lengths[k] || a.byteLength === 0) {
        throw new TypeError(`The parameter array of "${st.names[k]}" is not a Float32Array of length ${st.lengths[k]}.`);
      }
      list.push(a);
    }
    return list;
  }
  function sameLayout(a, b) {
    if (!a || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
    return true;
  }
  function intact(st) {
    for (const a of st.flatIn) if (a.byteLength === 0) return false;
    for (const a of st.flatOut) if (a.length !== QUANTUM) return false;
    return true;
  }

  // One render quantum: 2 = process() returned truthy, 1 = falsy,
  // 0 = no processor (yet), -1 = it failed.
  // https://webaudio.github.io/web-audio-api/#rendering-loop (step 4.6)
  N.setHook('awRender', function awRender(node) {
    const st = procs.get(node);
    if (!st) return 0;
    if (st.failed) return -1;
    const proc = st.proc;
    let result;
    try {
      const L = N.layout();
      if (!sameLayout(st.layout, L) || !intact(st)) build(st, L);
      else for (const a of st.flatOut) a.fill(0);
      N.load(st.flatIn.concat(paramArrays(st)));
      const fn = proc.process;
      if (typeof fn !== 'function') throw new TypeError("Failed to execute 'process' on 'AudioWorkletProcessor': The 'process' property is not callable.");
      result = fn.call(proc, st.inputs, st.outputs, st.params);
    } catch (e) {
      st.failed = true;
      N.failed(node, e);
      report(e);
      return -1;
    }
    N.store(st.flatOut);
    return result ? 2 : 1;
  });
})
