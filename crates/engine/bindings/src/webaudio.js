// The Web Audio API (see webaudio.rs): the WebIDL surface of contexts,
// nodes, params and buffers, with the spec's argument checks and
// exceptions; the graph itself renders in the engine through the natives
// `N`. Engine events arrive through `N.hook` as tasks.
//
// Spec: https://webaudio.github.io/web-audio-api/
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (msg, name) => new DOMException(msg, name);
  const fire = (target, ev) => N.dispatch(target, N.trusted(ev) || ev);
  const TOKEN = {};
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  // WebIDL members are enumerable.
  const enumerate = (C) => {
    for (const k of Object.getOwnPropertyNames(C.prototype)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, k);
      d.enumerable = true;
      Object.defineProperty(C.prototype, k, d);
    }
  };
  const iface = (C, name) => { enumerate(C); tag(C, name); global(name, C); };

  // ------------------------------------------------------------ WebIDL

  const what = (ctx) => ctx ? `Failed to execute '${ctx[1]}' on '${ctx[0]}': ` : '';
  const float = (v, ctx) => {
    const n = Math.fround(Number(v));
    if (!Number.isFinite(n)) throw new TypeError(what(ctx) + 'The provided float value is non-finite.');
    return n;
  };
  const ufloat = (v) => Math.fround(Number(v));
  const double = (v, ctx) => {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(what(ctx) + 'The provided double value is non-finite.');
    return n;
  };
  const udouble = (v) => Number(v);
  const ulong = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    const t = Math.trunc(n) % 4294967296;
    return t < 0 ? t + 4294967296 : t;
  };
  const enforceUlong = (v, ctx) => {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(what(ctx) + 'Value is not of type unsigned long.');
    const t = Math.trunc(n);
    if (t < 0 || t > 4294967295) throw new TypeError(what(ctx) + `Value is outside the 'unsigned long' value range.`);
    return t;
  };
  const enumValue = (v, values, type) => {
    const s = String(v);
    if (!values.includes(s)) throw new TypeError(`The provided value '${s}' is not a valid enum value of type ${type}.`);
    return s;
  };
  const dict = (o, ctx) => {
    if (o === undefined || o === null) return {};
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError(what(ctx) + "The provided value is not of type 'Dictionary'.");
    return o;
  };
  const floatSequence = (v, ctx) => {
    if (v instanceof Float32Array) {
      for (let i = 0; i < v.length; i++) if (!Number.isFinite(v[i])) throw new TypeError(what(ctx) + 'The provided float value is non-finite.');
      return Float32Array.from(v);
    }
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError(what(ctx) + 'The provided value cannot be converted to a sequence.');
    }
    return Float32Array.from(Array.from(v, (x) => float(x, ctx)));
  };
  const doubleSequence = (v, ctx) => {
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError(what(ctx) + 'The provided value cannot be converted to a sequence.');
    }
    return Float64Array.from(Array.from(v, (x) => double(x, ctx)));
  };

  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  function handler(P, name) {
    const slot = new WeakMap();
    def(P, 'on' + name, {
      get() { const h = slot.get(this); return h ? h.fn : null; },
      set(v) {
        const old = slot.get(this);
        if (old) this.removeEventListener(name, old.listener);
        if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
          const fn = v;
          const listener = function (e) {
            if (typeof fn !== 'function') return;
            const r = fn.call(this, e);
            if (r === false) e.preventDefault();
          };
          slot.set(this, { fn, listener });
          this.addEventListener(name, listener);
        } else {
          slot.delete(this);
        }
      },
    });
  }

  const S = new WeakMap();
  const state = (o) => {
    const s = S.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };

  const MIN_RATE = 3000, MAX_RATE = 768000, MAX_CHANNELS = 32;
  const checkRate = (r, what) => {
    if (!(r >= MIN_RATE && r <= MAX_RATE)) {
      throw fail(`${what}: The sample rate provided (${r}) is outside the range [${MIN_RATE}, ${MAX_RATE}].`, 'NotSupportedError');
    }
  };

  // ------------------------------------------------------------ AudioBuffer

  class AudioBuffer {
    constructor(options) {
      if (!new.target) throw new TypeError("Failed to construct 'AudioBuffer': Please use the 'new' operator.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'AudioBuffer': 1 argument required, but only 0 present.");
      if (options === TOKEN) { S.set(this, arguments[1]); return; }
      const o = dict(options, ['AudioBuffer', 'constructor']);
      if (o.length === undefined) throw new TypeError("Failed to construct 'AudioBuffer': required member length is undefined.");
      if (o.sampleRate === undefined) throw new TypeError("Failed to construct 'AudioBuffer': required member sampleRate is undefined.");
      const length = enforceUlong(o.length);
      const channels = o.numberOfChannels === undefined ? 1 : enforceUlong(o.numberOfChannels);
      const rate = float(o.sampleRate);
      S.set(this, newBufferState(channels, length, rate, "Failed to construct 'AudioBuffer'"));
    }
    get sampleRate() { return state(this).sampleRate; }
    get length() { return state(this).length; }
    get duration() { const s = state(this); return s.length / s.sampleRate; }
    get numberOfChannels() { return state(this).channels.length; }
    getChannelData(channel) {
      const s = state(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getChannelData' on 'AudioBuffer': 1 argument required, but only 0 present.");
      const c = ulong(channel);
      if (c >= s.channels.length) throw fail(`Failed to execute 'getChannelData' on 'AudioBuffer': channel index (${c}) exceeds number of channels (${s.channels.length})`, 'IndexSizeError');
      return s.channels[c];
    }
    copyFromChannel(destination, channelNumber, bufferOffset = 0) {
      const s = state(this);
      if (!(destination instanceof Float32Array)) throw new TypeError("Failed to execute 'copyFromChannel' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'.");
      const c = ulong(channelNumber);
      const off = ulong(bufferOffset);
      if (c >= s.channels.length) throw fail(`Failed to execute 'copyFromChannel' on 'AudioBuffer': The channelNumber provided (${c}) is outside the range [0, ${s.channels.length - 1}].`, 'IndexSizeError');
      const src = s.channels[c];
      if (off >= src.length) return;
      const n = Math.min(destination.length, src.length - off);
      destination.set(src.subarray(off, off + n));
    }
    copyToChannel(source, channelNumber, bufferOffset = 0) {
      const s = state(this);
      if (!(source instanceof Float32Array)) throw new TypeError("Failed to execute 'copyToChannel' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'.");
      const c = ulong(channelNumber);
      const off = ulong(bufferOffset);
      if (c >= s.channels.length) throw fail(`Failed to execute 'copyToChannel' on 'AudioBuffer': The channelNumber provided (${c}) is outside the range [0, ${s.channels.length - 1}].`, 'IndexSizeError');
      const dst = s.channels[c];
      if (off >= dst.length) return;
      const n = Math.min(source.length, dst.length - off);
      dst.set(source.subarray(0, n), off);
    }
  }
  function newBufferState(channels, length, rate, where) {
    if (channels < 1 || channels > MAX_CHANNELS) throw fail(`${where}: The number of channels provided (${channels}) is outside the range [1, ${MAX_CHANNELS}].`, 'NotSupportedError');
    if (length < 1) throw fail(`${where}: The number of frames provided (${length}) is less than or equal to the minimum bound (0).`, 'NotSupportedError');
    checkRate(rate, where);
    const list = [];
    for (let i = 0; i < channels; i++) list.push(new Float32Array(length));
    return { channels: list, length, sampleRate: rate };
  }
  const bufferFrom = (arrays, rate) => {
    const channels = arrays.map((ab) => new Float32Array(ab));
    const length = channels.length ? channels[0].length : 0;
    return new AudioBuffer(TOKEN, { channels, length, sampleRate: rate });
  };
  iface(AudioBuffer, 'AudioBuffer');

  // ------------------------------------------------------------ AudioParam

  class AudioParam {
    constructor(token, s) {
      if (token !== TOKEN) illegal();
      S.set(this, s);
    }
    get value() {
      const s = state(this);
      return N.pget(s.cid, s.id);
    }
    set value(v) {
      const s = state(this);
      const x = float(v, ['AudioParam', 'value']);
      const e = N.pset(s.cid, s.id, x);
      if (e) throw fail("Failed to set the 'value' property on 'AudioParam': the value overlaps a setValueCurveAtTime automation.", e);
    }
    get automationRate() { return state(this).rate; }
    set automationRate(v) {
      const s = state(this);
      const r = String(v);
      if (r !== 'a-rate' && r !== 'k-rate') return;
      if (s.fixed && r !== s.rate) throw fail(`Failed to set the 'automationRate' property on 'AudioParam': ${s.name}.automationRate cannot be changed from "${s.rate}" to "${r}"`, 'InvalidStateError');
      if (N.prate(s.cid, s.id, r)) s.rate = r;
    }
    get defaultValue() { return state(this).def; }
    get minValue() { return state(this).min; }
    get maxValue() { return state(this).max; }
    setValueAtTime(value, startTime) {
      const s = state(this);
      const c = ['AudioParam', 'setValueAtTime'];
      if (arguments.length < 2) throw new TypeError(what(c) + `2 arguments required, but only ${arguments.length} present.`);
      const v = float(value, c), t = double(startTime, c);
      if (t < 0) throw new RangeError(what(c) + `The start time provided (${t}) is less than the minimum bound (0).`);
      return auto(this, s, 'set', v, t, 0);
    }
    linearRampToValueAtTime(value, endTime) {
      const s = state(this);
      const c = ['AudioParam', 'linearRampToValueAtTime'];
      if (arguments.length < 2) throw new TypeError(what(c) + `2 arguments required, but only ${arguments.length} present.`);
      const v = float(value, c), t = double(endTime, c);
      if (t < 0) throw new RangeError(what(c) + `The end time provided (${t}) is less than the minimum bound (0).`);
      return auto(this, s, 'linear', v, t, 0);
    }
    exponentialRampToValueAtTime(value, endTime) {
      const s = state(this);
      const c = ['AudioParam', 'exponentialRampToValueAtTime'];
      if (arguments.length < 2) throw new TypeError(what(c) + `2 arguments required, but only ${arguments.length} present.`);
      const v = float(value, c), t = double(endTime, c);
      if (v === 0) throw new RangeError(what(c) + 'The float target value provided (0) should not be in the range (-1.40130e-45, 1.40130e-45).');
      if (t < 0) throw new RangeError(what(c) + `The end time provided (${t}) is less than the minimum bound (0).`);
      return auto(this, s, 'exp', v, t, 0);
    }
    setTargetAtTime(target, startTime, timeConstant) {
      const s = state(this);
      const c = ['AudioParam', 'setTargetAtTime'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      const v = float(target, c), t = double(startTime, c), tau = float(timeConstant, c);
      if (t < 0) throw new RangeError(what(c) + `The start time provided (${t}) is less than the minimum bound (0).`);
      if (tau < 0) throw new RangeError(what(c) + `The time constant provided (${tau}) is less than the minimum bound (0).`);
      return auto(this, s, 'target', v, t, tau);
    }
    setValueCurveAtTime(values, startTime, duration) {
      const s = state(this);
      const c = ['AudioParam', 'setValueCurveAtTime'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      const curve = floatSequence(values, c);
      const t = double(startTime, c), d = double(duration, c);
      if (t < 0) throw new RangeError(what(c) + `The start time provided (${t}) is less than the minimum bound (0).`);
      if (!(d > 0)) throw new RangeError(what(c) + `The duration provided (${d}) is less than or equal to the minimum bound (0).`);
      if (curve.length < 2) throw fail(what(c) + `The curve length provided (${curve.length}) is less than the minimum bound (2).`, 'InvalidStateError');
      return auto(this, s, 'curve', curve, t, d);
    }
    cancelScheduledValues(cancelTime) {
      const s = state(this);
      const c = ['AudioParam', 'cancelScheduledValues'];
      if (arguments.length < 1) throw new TypeError(what(c) + '1 argument required, but only 0 present.');
      const t = double(cancelTime, c);
      if (t < 0) throw new RangeError(what(c) + `The cancel time provided (${t}) is less than the minimum bound (0).`);
      return auto(this, s, 'cancel', t, 0, 0);
    }
    cancelAndHoldAtTime(cancelTime) {
      const s = state(this);
      const c = ['AudioParam', 'cancelAndHoldAtTime'];
      if (arguments.length < 1) throw new TypeError(what(c) + '1 argument required, but only 0 present.');
      const t = double(cancelTime, c);
      if (t < 0) throw new RangeError(what(c) + `The cancel time provided (${t}) is less than the minimum bound (0).`);
      return auto(this, s, 'hold', t, 0, 0);
    }
  }
  function auto(param, s, op, a, b, c) {
    const e = N.auto(s.cid, s.id, op, a, b, c);
    if (e === 'RangeError') throw new RangeError('Invalid automation.');
    if (e) throw fail(`Failed to execute automation on 'AudioParam': the event overlaps an existing setValueCurveAtTime automation.`, e);
    return param;
  }
  iface(AudioParam, 'AudioParam');

  // A param from the 5 numbers the natives return (id, default, min, max,
  // k-rate) at `at`; `owner` stays reachable from it.
  const makeParam = (cs, info, at, owner, name, fixed) => {
    const p = new AudioParam(TOKEN, {
      cid: cs.id, id: info[at], def: info[at + 1], min: info[at + 2], max: info[at + 3],
      rate: info[at + 4] ? 'k-rate' : 'a-rate', fixed: !!fixed, owner, name,
    });
    return p;
  };

  // ------------------------------------------------------------ AudioNode

  const MODES = ['max', 'clamped-max', 'explicit'];
  const INTERPS = ['speakers', 'discrete'];

  class AudioNode extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
    get context() { return state(this).context; }
    get numberOfInputs() { return state(this).inputs; }
    get numberOfOutputs() { return state(this).outputs; }
    get channelCount() { return state(this).count; }
    set channelCount(v) {
      const s = state(this);
      setCount(s, enforceUlong(v, ['AudioNode', 'channelCount']), "Failed to set the 'channelCount' property on 'AudioNode'");
      sendChannels(s);
    }
    get channelCountMode() { return state(this).mode; }
    set channelCountMode(v) {
      const s = state(this);
      const m = String(v);
      if (!MODES.includes(m)) return;
      setMode(s, m, "Failed to set the 'channelCountMode' property on 'AudioNode'");
      sendChannels(s);
    }
    get channelInterpretation() { return state(this).interp; }
    set channelInterpretation(v) {
      const s = state(this);
      const m = String(v);
      if (!INTERPS.includes(m)) return;
      setInterp(s, m, "Failed to set the 'channelInterpretation' property on 'AudioNode'");
      sendChannels(s);
    }
    connect(destination, output = 0, input = 0) {
      const s = state(this);
      const c = ['AudioNode', 'connect'];
      if (arguments.length < 1) throw new TypeError(what(c) + '1 argument required, but only 0 present.');
      const out = ulong(output);
      if (destination instanceof AudioParam) {
        const p = state(destination);
        if (p.cid !== s.cs.id) throw fail(what(c) + 'cannot connect to an AudioParam belonging to a different audio context.', 'InvalidAccessError');
        if (out >= s.outputs) throw fail(what(c) + `output index (${out}) exceeds number of outputs (${s.outputs}).`, 'IndexSizeError');
        N.connectParam(s.cs.id, s.id, out, p.id);
        return undefined;
      }
      const d = destination !== null && typeof destination === 'object' ? S.get(destination) : undefined;
      if (!d || !(destination instanceof AudioNode)) throw new TypeError(what(c) + "parameter 1 is not of type 'AudioNode'.");
      if (d.cs !== s.cs) throw fail(what(c) + 'cannot connect to an AudioNode belonging to a different audio context.', 'InvalidAccessError');
      const inp = ulong(input);
      if (out >= s.outputs) throw fail(what(c) + `output index (${out}) exceeds number of outputs (${s.outputs}).`, 'IndexSizeError');
      if (inp >= d.inputs) throw fail(what(c) + `input index (${inp}) exceeds number of inputs (${d.inputs}).`, 'IndexSizeError');
      N.connect(s.cs.id, s.id, out, d.id, inp);
      return destination;
    }
    disconnect(a, b, c) {
      const s = state(this);
      const ctx = ['AudioNode', 'disconnect'];
      const n = arguments.length;
      const cid = s.cs.id;
      if (n === 0) {
        N.disconnect(cid, s.id, -1, -1, -1);
        N.disconnectParam(cid, s.id, -1, -1);
        return;
      }
      if (typeof a === 'number' || (n >= 1 && !(a instanceof AudioNode) && !(a instanceof AudioParam) && (typeof a !== 'object' || a === null))) {
        const out = ulong(a);
        if (out >= s.outputs) throw fail(what(ctx) + `The output index provided (${out}) is outside the range [0, ${s.outputs - 1}].`, 'IndexSizeError');
        N.disconnect(cid, s.id, out, -1, -1);
        N.disconnectParam(cid, s.id, out, -1);
        return;
      }
      if (a instanceof AudioParam) {
        const p = state(a);
        let out = -1;
        if (n >= 2) {
          out = ulong(b);
          if (out >= s.outputs) throw fail(what(ctx) + `The output index provided (${out}) is outside the range [0, ${s.outputs - 1}].`, 'IndexSizeError');
        }
        if (p.cid !== cid || !N.connectedParam(cid, s.id, out, p.id)) throw fail(what(ctx) + 'the given AudioParam is not connected.', 'InvalidAccessError');
        N.disconnectParam(cid, s.id, out, p.id);
        return;
      }
      const d = S.get(a);
      if (!(a instanceof AudioNode) || !d) throw new TypeError(what(ctx) + "parameter 1 is not of type 'AudioNode'.");
      let out = -1, inp = -1;
      if (n >= 2) {
        out = ulong(b);
        if (out >= s.outputs) throw fail(what(ctx) + `The output index provided (${out}) is outside the range [0, ${s.outputs - 1}].`, 'IndexSizeError');
      }
      if (n >= 3) {
        inp = ulong(c);
        if (inp >= d.inputs) throw fail(what(ctx) + `The input index provided (${inp}) is outside the range [0, ${d.inputs - 1}].`, 'IndexSizeError');
      }
      if (d.cs !== s.cs || !N.connected(cid, s.id, out, d.id, inp)) throw fail(what(ctx) + 'the given destination is not connected.', 'InvalidAccessError');
      N.disconnect(cid, s.id, out, d.id, inp);
    }
  }
  iface(AudioNode, 'AudioNode');

  const sendChannels = (s) => N.channels(s.cs.id, s.id, s.count, s.mode, s.interp);
  function setCount(s, n, where) {
    const r = s.rules;
    if (r.countFixed !== undefined) {
      if (n !== r.countFixed) throw fail(`${where}: channelCount cannot be changed from ${r.countFixed} to ${n}`, r.countError || 'InvalidStateError');
    } else {
      if (n === 0 || n > MAX_CHANNELS) throw fail(`${where}: The channel count provided (${n}) is outside the range [1, ${MAX_CHANNELS}].`, 'NotSupportedError');
      if (r.countMax !== undefined && n > r.countMax) throw fail(`${where}: The channel count provided (${n}) is outside the range [1, ${r.countMax}].`, r.countMaxError || 'NotSupportedError');
    }
    s.count = n;
  }
  function setMode(s, m, where) {
    const r = s.rules;
    if (r.modeFixed !== undefined && m !== r.modeFixed) throw fail(`${where}: channelCountMode cannot be changed from '${r.modeFixed}' to '${m}'`, r.modeError || 'InvalidStateError');
    if (r.noMax && m === 'max') throw fail(`${where}: channelCountMode cannot be set to 'max'`, 'NotSupportedError');
    s.mode = m;
  }
  function setInterp(s, m, where) {
    const r = s.rules;
    if (r.interpFixed !== undefined && m !== r.interpFixed) throw fail(`${where}: channelInterpretation cannot be changed from '${r.interpFixed}' to '${m}'`, 'InvalidStateError');
    s.interp = m;
  }

  // Creates the engine node behind `node`; `opts` are the AudioNodeOptions.
  function initNode(node, context, kind, a, b, cfg, opts, where, made) {
    const cs = ctxState(context, where);
    const info = made || N.node(cs.id, node, kind, a, b);
    const s = {
      context, cs, id: info[0], inputs: cfg.inputs, outputs: cfg.outputs,
      count: cfg.count === undefined ? 2 : cfg.count, mode: cfg.mode || 'max', interp: cfg.interp || 'speakers',
      rules: cfg.rules || {}, params: [], info,
    };
    S.set(node, s);
    if (opts) {
      if (opts.channelCount !== undefined) setCount(s, ulong(opts.channelCount), where);
      if (opts.channelCountMode !== undefined) setMode(s, enumValue(opts.channelCountMode, MODES, 'ChannelCountMode'), where);
      if (opts.channelInterpretation !== undefined) setInterp(s, enumValue(opts.channelInterpretation, INTERPS, 'ChannelInterpretation'), where);
    }
    sendChannels(s);
    return s;
  }
  // The params of a new node, in the engine's order.
  function params(node, s, names, fixed) {
    const out = {};
    names.forEach((name, i) => {
      out[name] = makeParam(s.cs, s.info, 1 + i * 5, node, name, fixed);
    });
    s.params = out;
    return out;
  }
  const initParam = (s, p, v, ctx) => {
    if (v === undefined) return;
    N.pinit(s.cs.id, state(p).id, float(v, ctx));
  };
  const ctxState = (context, where) => {
    const cs = context !== null && typeof context === 'object' ? S.get(context) : undefined;
    if (!cs || !(context instanceof BaseAudioContext)) throw new TypeError(`${where}: parameter 1 is not of type 'BaseAudioContext'.`);
    return cs;
  };

  // ------------------------------------------------------------ AudioScheduledSourceNode

  class AudioScheduledSourceNode extends AudioNode {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super(TOKEN);
    }
    start(when = 0) {
      const s = state(this);
      const c = [s.name || 'AudioScheduledSourceNode', 'start'];
      const t = double(when, c);
      if (s.started) throw fail(what(c) + 'cannot call start more than once.', 'InvalidStateError');
      if (t < 0) throw new RangeError(what(c) + `The start time provided (${t}) is less than the minimum bound (0).`);
      s.started = true;
      autoResume(s.cs);
      N.start(s.cs.id, s.id, t, 0, -1);
    }
    stop(when = 0) {
      const s = state(this);
      const c = [s.name || 'AudioScheduledSourceNode', 'stop'];
      const t = double(when, c);
      if (!s.started) throw fail(what(c) + 'cannot call stop without calling start first.', 'InvalidStateError');
      if (t < 0) throw new RangeError(what(c) + `The stop time provided (${t}) is less than the minimum bound (0).`);
      N.stop(s.cs.id, s.id, t);
    }
  }
  handler(AudioScheduledSourceNode.prototype, 'ended');
  iface(AudioScheduledSourceNode, 'AudioScheduledSourceNode');

  // ------------------------------------------------------------ source nodes

  const OSC_TYPES = ['sine', 'square', 'sawtooth', 'triangle', 'custom'];

  class OscillatorNode extends AudioScheduledSourceNode {
    constructor(context, options) {
      const where = "Failed to construct 'OscillatorNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const type = o.type === undefined ? 'sine' : enumValue(o.type, OSC_TYPES, 'OscillatorType');
      let wave = null;
      if (o.periodicWave !== undefined) {
        if (!(o.periodicWave instanceof PeriodicWave)) throw new TypeError(`${where}: member periodicWave is not of type 'PeriodicWave'.`);
        wave = o.periodicWave;
      }
      if (type === 'custom' && !wave) throw fail(`${where}: A PeriodicWave must be specified if the type is set to "custom"`, 'InvalidStateError');
      const s = initNode(this, context, 'oscillator', wave ? 'custom' : type, wave ? state(wave).id : 0, { inputs: 0, outputs: 1 }, o, where);
      s.name = 'OscillatorNode';
      s.type = wave ? 'custom' : type;
      s.wave = wave;
      const p = params(this, s, ['frequency', 'detune']);
      initParam(s, p.frequency, o.frequency);
      initParam(s, p.detune, o.detune);
    }
    get frequency() { return state(this).params.frequency; }
    get detune() { return state(this).params.detune; }
    get type() { return state(this).type; }
    set type(v) {
      const s = state(this);
      const t = String(v);
      if (!OSC_TYPES.includes(t)) return;
      if (t === 'custom') throw fail("Failed to set the 'type' property on 'OscillatorNode': 'type' cannot be set directly to 'custom'.  Use setPeriodicWave() to create a custom Oscillator type.", 'InvalidStateError');
      s.type = t;
      s.wave = null;
      N.osc(s.cs.id, s.id, t, 0);
    }
    setPeriodicWave(periodicWave) {
      const s = state(this);
      if (!(periodicWave instanceof PeriodicWave)) throw new TypeError("Failed to execute 'setPeriodicWave' on 'OscillatorNode': parameter 1 is not of type 'PeriodicWave'.");
      s.type = 'custom';
      s.wave = periodicWave;
      N.osc(s.cs.id, s.id, 'custom', state(periodicWave).id);
    }
  }
  iface(OscillatorNode, 'OscillatorNode');

  class AudioBufferSourceNode extends AudioScheduledSourceNode {
    constructor(context, options) {
      const where = "Failed to construct 'AudioBufferSourceNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'buffer', 0, 0, { inputs: 0, outputs: 1 }, o, where);
      s.name = 'AudioBufferSourceNode';
      s.buffer = null;
      s.loop = false;
      s.loopStart = 0;
      s.loopEnd = 0;
      const p = params(this, s, ['playbackRate', 'detune'], true);
      initParam(s, p.playbackRate, o.playbackRate);
      initParam(s, p.detune, o.detune);
      if (o.buffer !== undefined && o.buffer !== null) this.buffer = o.buffer;
      if (o.loop !== undefined) s.loop = !!o.loop;
      if (o.loopStart !== undefined) s.loopStart = double(o.loopStart);
      if (o.loopEnd !== undefined) s.loopEnd = double(o.loopEnd);
      sendLoop(s);
    }
    get buffer() { return state(this).buffer; }
    set buffer(v) {
      const s = state(this);
      if (v !== null && !(v instanceof AudioBuffer)) throw new TypeError("Failed to set the 'buffer' property on 'AudioBufferSourceNode': The provided value is not of type 'AudioBuffer'.");
      if (v !== null && s.bufferSet) throw fail("Failed to set the 'buffer' property on 'AudioBufferSourceNode': Cannot set buffer to non-null after it has been already been set to a non-null buffer", 'InvalidStateError');
      if (v !== null) s.bufferSet = true;
      s.buffer = v;
      sendBuffer(s);
    }
    get playbackRate() { return state(this).params.playbackRate; }
    get detune() { return state(this).params.detune; }
    get loop() { return state(this).loop; }
    set loop(v) { const s = state(this); s.loop = !!v; sendLoop(s); }
    get loopStart() { return state(this).loopStart; }
    set loopStart(v) { const s = state(this); s.loopStart = double(v, ['AudioBufferSourceNode', 'loopStart']); sendLoop(s); }
    get loopEnd() { return state(this).loopEnd; }
    set loopEnd(v) { const s = state(this); s.loopEnd = double(v, ['AudioBufferSourceNode', 'loopEnd']); sendLoop(s); }
    start(when = 0, offset = 0, duration) {
      const s = state(this);
      const c = ['AudioBufferSourceNode', 'start'];
      const t = double(when, c), off = double(offset, c);
      const d = duration === undefined ? -1 : double(duration, c);
      if (s.started) throw fail(what(c) + 'cannot call start more than once.', 'InvalidStateError');
      if (t < 0) throw new RangeError(what(c) + `The start time provided (${t}) is less than the minimum bound (0).`);
      if (off < 0) throw new RangeError(what(c) + `The offset provided (${off}) is less than the minimum bound (0).`);
      if (duration !== undefined && d < 0) throw new RangeError(what(c) + `The duration provided (${d}) is less than the minimum bound (0).`);
      s.started = true;
      autoResume(s.cs);
      N.start(s.cs.id, s.id, t, off, d);
    }
  }
  const sendBuffer = (s) => {
    const b = s.buffer ? state(s.buffer) : null;
    N.buffer(s.cs.id, s.id, b ? b.channels : null, b ? b.sampleRate : 0);
  };
  const sendLoop = (s) => N.loop(s.cs.id, s.id, s.loop, s.loopStart, s.loopEnd);
  iface(AudioBufferSourceNode, 'AudioBufferSourceNode');

  class ConstantSourceNode extends AudioScheduledSourceNode {
    constructor(context, options) {
      const where = "Failed to construct 'ConstantSourceNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'constant', 0, 0, { inputs: 0, outputs: 1 }, o, where);
      s.name = 'ConstantSourceNode';
      const p = params(this, s, ['offset']);
      initParam(s, p.offset, o.offset);
    }
    get offset() { return state(this).params.offset; }
  }
  iface(ConstantSourceNode, 'ConstantSourceNode');

  // ------------------------------------------------------------ effect nodes

  class GainNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'GainNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'gain', 0, 0, { inputs: 1, outputs: 1 }, o, where);
      const p = params(this, s, ['gain']);
      initParam(s, p.gain, o.gain);
    }
    get gain() { return state(this).params.gain; }
  }
  iface(GainNode, 'GainNode');

  class DelayNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'DelayNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const max = o.maxDelayTime === undefined ? 1 : double(o.maxDelayTime);
      if (!(max > 0 && max < 180)) throw fail(`${where}: The max delay time provided (${max}) is outside the range (0, 180).`, 'NotSupportedError');
      ctxState(context, where);
      const s = initNode(this, context, 'delay', max, 0, { inputs: 1, outputs: 1 }, o, where);
      const p = params(this, s, ['delayTime']);
      initParam(s, p.delayTime, o.delayTime);
    }
    get delayTime() { return state(this).params.delayTime; }
  }
  iface(DelayNode, 'DelayNode');

  const BIQUAD_TYPES = ['lowpass', 'highpass', 'bandpass', 'lowshelf', 'highshelf', 'peaking', 'notch', 'allpass'];

  const checkResponse = (c, f, m, p) => {
    for (const [a, n] of [[f, 1], [m, 2], [p, 3]]) {
      if (!(a instanceof Float32Array)) throw new TypeError(what(c) + `parameter ${n} is not of type 'Float32Array'.`);
    }
    if (m.length !== f.length || p.length !== f.length) {
      throw fail(what(c) + `The length of the frequency, magnitude and phase arrays must match (${f.length}, ${m.length}, ${p.length}).`, 'InvalidAccessError');
    }
  };

  class BiquadFilterNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'BiquadFilterNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const type = o.type === undefined ? 'lowpass' : enumValue(o.type, BIQUAD_TYPES, 'BiquadFilterType');
      const s = initNode(this, context, 'biquad', type, 0, { inputs: 1, outputs: 1 }, o, where);
      s.type = type;
      const p = params(this, s, ['frequency', 'detune', 'Q', 'gain']);
      initParam(s, p.Q, o.Q);
      initParam(s, p.detune, o.detune);
      initParam(s, p.frequency, o.frequency);
      initParam(s, p.gain, o.gain);
    }
    get type() { return state(this).type; }
    set type(v) {
      const s = state(this);
      const t = String(v);
      if (!BIQUAD_TYPES.includes(t)) return;
      s.type = t;
      N.biquad(s.cs.id, s.id, t);
    }
    get frequency() { return state(this).params.frequency; }
    get detune() { return state(this).params.detune; }
    get Q() { return state(this).params.Q; }
    get gain() { return state(this).params.gain; }
    getFrequencyResponse(frequencyHz, magResponse, phaseResponse) {
      const s = state(this);
      const c = ['BiquadFilterNode', 'getFrequencyResponse'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      checkResponse(c, frequencyHz, magResponse, phaseResponse);
      const p = s.params;
      N.response(s.cs.id, s.id, [state(p.frequency).id, state(p.detune).id, state(p.Q).id, state(p.gain).id], frequencyHz, magResponse, phaseResponse);
    }
  }
  iface(BiquadFilterNode, 'BiquadFilterNode');

  class IIRFilterNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'IIRFilterNode'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      super(TOKEN);
      const o = dict(options);
      if (o.feedforward === undefined) throw new TypeError(`${where}: required member feedforward is undefined.`);
      if (o.feedback === undefined) throw new TypeError(`${where}: required member feedback is undefined.`);
      const ff = doubleSequence(o.feedforward), fb = doubleSequence(o.feedback);
      if (ff.length < 1 || ff.length > 20) throw fail(`${where}: The number of feedforward coefficients provided (${ff.length}) is outside the range [1, 20].`, 'NotSupportedError');
      if (fb.length < 1 || fb.length > 20) throw fail(`${where}: The number of feedback coefficients provided (${fb.length}) is outside the range [1, 20].`, 'NotSupportedError');
      if (ff.every((v) => v === 0)) throw fail(`${where}: At least one feedforward coefficient must be non-zero.`, 'InvalidStateError');
      if (fb[0] === 0) throw fail(`${where}: First feedback coefficient cannot be zero.`, 'InvalidStateError');
      initNode(this, context, 'iir', ff, fb, { inputs: 1, outputs: 1 }, o, where);
    }
    getFrequencyResponse(frequencyHz, magResponse, phaseResponse) {
      const s = state(this);
      const c = ['IIRFilterNode', 'getFrequencyResponse'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      checkResponse(c, frequencyHz, magResponse, phaseResponse);
      N.response(s.cs.id, s.id, null, frequencyHz, magResponse, phaseResponse);
    }
  }
  iface(IIRFilterNode, 'IIRFilterNode');

  const OVERSAMPLE = ['none', '2x', '4x'];

  class WaveShaperNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'WaveShaperNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'shaper', 0, 0, { inputs: 1, outputs: 1 }, o, where);
      s.curve = null;
      s.oversample = o.oversample === undefined ? 'none' : enumValue(o.oversample, OVERSAMPLE, 'OverSampleType');
      if (o.curve !== undefined && o.curve !== null) {
        const curve = floatSequence(o.curve, ['WaveShaperNode', 'constructor']);
        if (curve.length < 2) throw fail(`${where}: The curve length provided (${curve.length}) is less than the minimum bound (2).`, 'InvalidStateError');
        s.curve = curve;
      }
      sendShaper(s);
    }
    get curve() { return state(this).curve; }
    set curve(v) {
      const s = state(this);
      const where = "Failed to set the 'curve' property on 'WaveShaperNode'";
      if (v === null || v === undefined) { s.curve = null; sendShaper(s); return; }
      if (!(v instanceof Float32Array)) throw new TypeError(`${where}: The provided value is not of type 'Float32Array'.`);
      if (v.length < 2) throw fail(`${where}: The curve length provided (${v.length}) is less than the minimum bound (2).`, 'InvalidStateError');
      if (s.curveSet) throw fail(`${where}: Cannot set curve again once it has been set to a non-null value.`, 'InvalidStateError');
      s.curveSet = true;
      s.curve = v;
      sendShaper(s);
    }
    get oversample() { return state(this).oversample; }
    set oversample(v) {
      const s = state(this);
      const t = String(v);
      if (!OVERSAMPLE.includes(t)) return;
      s.oversample = t;
      sendShaper(s);
    }
  }
  const sendShaper = (s) => N.shaper(s.cs.id, s.id, s.curve ? Float32Array.from(s.curve) : null, s.oversample);
  iface(WaveShaperNode, 'WaveShaperNode');

  const CLAMPED_2 = { countMax: 2, noMax: true };

  class StereoPannerNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'StereoPannerNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'stereo', 0, 0, { inputs: 1, outputs: 1, mode: 'clamped-max', rules: CLAMPED_2 }, o, where);
      const p = params(this, s, ['pan']);
      initParam(s, p.pan, o.pan);
    }
    get pan() { return state(this).params.pan; }
  }
  iface(StereoPannerNode, 'StereoPannerNode');

  const PANNING = ['equalpower', 'HRTF'];
  const DISTANCE = ['linear', 'inverse', 'exponential'];

  class PannerNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'PannerNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'panner', 0, 0, { inputs: 1, outputs: 1, mode: 'clamped-max', rules: CLAMPED_2 }, o, where);
      const p = params(this, s, ['positionX', 'positionY', 'positionZ', 'orientationX', 'orientationY', 'orientationZ']);
      s.panningModel = o.panningModel === undefined ? 'equalpower' : enumValue(o.panningModel, PANNING, 'PanningModelType');
      s.distanceModel = o.distanceModel === undefined ? 'inverse' : enumValue(o.distanceModel, DISTANCE, 'DistanceModelType');
      for (const k of ['positionX', 'positionY', 'positionZ', 'orientationX', 'orientationY', 'orientationZ']) initParam(s, p[k], o[k]);
      s.refDistance = 1; s.maxDistance = 10000; s.rolloffFactor = 1;
      s.coneInnerAngle = 360; s.coneOuterAngle = 360; s.coneOuterGain = 0;
      for (const k of ['refDistance', 'maxDistance', 'rolloffFactor', 'coneInnerAngle', 'coneOuterAngle', 'coneOuterGain']) {
        if (o[k] !== undefined) this[k] = o[k];
      }
      sendPanner(s);
    }
    get panningModel() { return state(this).panningModel; }
    set panningModel(v) { const t = String(v); if (PANNING.includes(t)) state(this).panningModel = t; }
    get distanceModel() { return state(this).distanceModel; }
    set distanceModel(v) { const s = state(this); const t = String(v); if (DISTANCE.includes(t)) { s.distanceModel = t; sendPanner(s); } }
    get positionX() { return state(this).params.positionX; }
    get positionY() { return state(this).params.positionY; }
    get positionZ() { return state(this).params.positionZ; }
    get orientationX() { return state(this).params.orientationX; }
    get orientationY() { return state(this).params.orientationY; }
    get orientationZ() { return state(this).params.orientationZ; }
    get refDistance() { return state(this).refDistance; }
    set refDistance(v) {
      const s = state(this);
      const x = double(v, ['PannerNode', 'refDistance']);
      if (x < 0) throw new RangeError(`Failed to set the 'refDistance' property on 'PannerNode': The refDistance provided (${x}) is less than the minimum bound (0).`);
      s.refDistance = x; sendPanner(s);
    }
    get maxDistance() { return state(this).maxDistance; }
    set maxDistance(v) {
      const s = state(this);
      const x = double(v, ['PannerNode', 'maxDistance']);
      if (!(x > 0)) throw new RangeError(`Failed to set the 'maxDistance' property on 'PannerNode': The maxDistance provided (${x}) is less than or equal to the minimum bound (0).`);
      s.maxDistance = x; sendPanner(s);
    }
    get rolloffFactor() { return state(this).rolloffFactor; }
    set rolloffFactor(v) {
      const s = state(this);
      const x = double(v, ['PannerNode', 'rolloffFactor']);
      if (x < 0) throw new RangeError(`Failed to set the 'rolloffFactor' property on 'PannerNode': The rolloffFactor provided (${x}) is less than the minimum bound (0).`);
      s.rolloffFactor = x; sendPanner(s);
    }
    get coneInnerAngle() { return state(this).coneInnerAngle; }
    set coneInnerAngle(v) { const s = state(this); s.coneInnerAngle = double(v, ['PannerNode', 'coneInnerAngle']); sendPanner(s); }
    get coneOuterAngle() { return state(this).coneOuterAngle; }
    set coneOuterAngle(v) { const s = state(this); s.coneOuterAngle = double(v, ['PannerNode', 'coneOuterAngle']); sendPanner(s); }
    get coneOuterGain() { return state(this).coneOuterGain; }
    set coneOuterGain(v) {
      const s = state(this);
      const x = double(v, ['PannerNode', 'coneOuterGain']);
      if (x < 0 || x > 1) throw fail(`Failed to set the 'coneOuterGain' property on 'PannerNode': The coneOuterGain provided (${x}) is outside the range [0, 1].`, 'InvalidStateError');
      s.coneOuterGain = x; sendPanner(s);
    }
    setPosition(x, y, z) {
      const s = state(this);
      const c = ['PannerNode', 'setPosition'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      const v = [float(x, c), float(y, c), float(z, c)];
      ['positionX', 'positionY', 'positionZ'].forEach((k, i) => { s.params[k].value = v[i]; });
    }
    setOrientation(x, y, z) {
      const s = state(this);
      const c = ['PannerNode', 'setOrientation'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      const v = [float(x, c), float(y, c), float(z, c)];
      ['orientationX', 'orientationY', 'orientationZ'].forEach((k, i) => { s.params[k].value = v[i]; });
    }
  }
  const sendPanner = (s) => N.panner(s.cs.id, s.id, s.distanceModel, s.refDistance, s.maxDistance, s.rolloffFactor, s.coneInnerAngle, s.coneOuterAngle, s.coneOuterGain);
  iface(PannerNode, 'PannerNode');

  class ConvolverNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'ConvolverNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'convolver', 0, 0, { inputs: 1, outputs: 1, mode: 'clamped-max', rules: CLAMPED_2 }, o, where);
      s.buffer = null;
      s.normalize = !o.disableNormalization;
      if (o.buffer !== undefined && o.buffer !== null) setConvolverBuffer(s, o.buffer, where);
    }
    get buffer() { return state(this).buffer; }
    set buffer(v) { setConvolverBuffer(state(this), v, "Failed to set the 'buffer' property on 'ConvolverNode'"); }
    get normalize() { return state(this).normalize; }
    set normalize(v) { state(this).normalize = !!v; }
  }
  function setConvolverBuffer(s, v, where) {
    if (v !== null && !(v instanceof AudioBuffer)) throw new TypeError(`${where}: The provided value is not of type 'AudioBuffer'.`);
    if (v !== null) {
      const b = state(v);
      const n = b.channels.length;
      if (n !== 1 && n !== 2 && n !== 4) throw fail(`${where}: The buffer must have 1, 2, or 4 channels, not ${n}`, 'NotSupportedError');
      if (b.sampleRate !== s.cs.sampleRate) throw fail(`${where}: The buffer sample rate ${b.sampleRate} does not match the context rate ${s.cs.sampleRate} Hz.`, 'NotSupportedError');
      N.convolver(s.cs.id, s.id, b.channels, b.sampleRate, s.normalize);
    } else {
      N.convolver(s.cs.id, s.id, null, 0, s.normalize);
    }
    s.buffer = v;
  }
  iface(ConvolverNode, 'ConvolverNode');

  class DynamicsCompressorNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'DynamicsCompressorNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'compressor', 0, 0, { inputs: 1, outputs: 1, mode: 'clamped-max', rules: CLAMPED_2 }, o, where);
      const p = params(this, s, ['threshold', 'knee', 'ratio', 'attack', 'release'], true);
      for (const k of ['attack', 'knee', 'ratio', 'release', 'threshold']) initParam(s, p[k], o[k]);
    }
    get threshold() { return state(this).params.threshold; }
    get knee() { return state(this).params.knee; }
    get ratio() { return state(this).params.ratio; }
    get attack() { return state(this).params.attack; }
    get release() { return state(this).params.release; }
    get reduction() { const s = state(this); return Math.fround(N.reduction(s.cs.id, s.id)); }
  }
  iface(DynamicsCompressorNode, 'DynamicsCompressorNode');

  class AnalyserNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'AnalyserNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const s = initNode(this, context, 'analyser', 0, 0, { inputs: 1, outputs: 1 }, o, where);
      s.fftSize = 2048; s.minDecibels = -100; s.maxDecibels = -30; s.smoothing = 0.8;
      if (o.fftSize !== undefined) this.fftSize = o.fftSize;
      const min = o.minDecibels === undefined ? -100 : double(o.minDecibels);
      const max = o.maxDecibels === undefined ? -30 : double(o.maxDecibels);
      if (!(min < max)) throw fail(`${where}: minDecibels (${min}) must be less than maxDecibels (${max}).`, 'IndexSizeError');
      s.minDecibels = min; s.maxDecibels = max;
      if (o.smoothingTimeConstant !== undefined) this.smoothingTimeConstant = o.smoothingTimeConstant;
      sendAnalyser(s);
    }
    get fftSize() { return state(this).fftSize; }
    set fftSize(v) {
      const s = state(this);
      const n = ulong(v);
      if (n < 32 || n > 32768 || (n & (n - 1)) !== 0) throw fail(`Failed to set the 'fftSize' property on 'AnalyserNode': The value provided (${n}) is not a power of two in [32, 32768].`, 'IndexSizeError');
      s.fftSize = n; sendAnalyser(s);
    }
    get frequencyBinCount() { return state(this).fftSize / 2; }
    get minDecibels() { return state(this).minDecibels; }
    set minDecibels(v) {
      const s = state(this);
      const x = double(v, ['AnalyserNode', 'minDecibels']);
      if (!(x < s.maxDecibels)) throw fail(`Failed to set the 'minDecibels' property on 'AnalyserNode': The minDecibels provided (${x}) is greater than or equal to the maxDecibels (${s.maxDecibels}).`, 'IndexSizeError');
      s.minDecibels = x; sendAnalyser(s);
    }
    get maxDecibels() { return state(this).maxDecibels; }
    set maxDecibels(v) {
      const s = state(this);
      const x = double(v, ['AnalyserNode', 'maxDecibels']);
      if (!(x > s.minDecibels)) throw fail(`Failed to set the 'maxDecibels' property on 'AnalyserNode': The maxDecibels provided (${x}) is less than or equal to the minDecibels (${s.minDecibels}).`, 'IndexSizeError');
      s.maxDecibels = x; sendAnalyser(s);
    }
    get smoothingTimeConstant() { return state(this).smoothing; }
    set smoothingTimeConstant(v) {
      const s = state(this);
      const x = double(v, ['AnalyserNode', 'smoothingTimeConstant']);
      if (x < 0 || x > 1) throw fail(`Failed to set the 'smoothingTimeConstant' property on 'AnalyserNode': The smoothing value provided (${x}) is outside the range [0, 1].`, 'IndexSizeError');
      s.smoothing = x; sendAnalyser(s);
    }
    getFloatFrequencyData(array) { analyserGet(this, array, Float32Array, 'ff', 'getFloatFrequencyData'); }
    getByteFrequencyData(array) { analyserGet(this, array, Uint8Array, 'bf', 'getByteFrequencyData'); }
    getFloatTimeDomainData(array) { analyserGet(this, array, Float32Array, 'ft', 'getFloatTimeDomainData'); }
    getByteTimeDomainData(array) { analyserGet(this, array, Uint8Array, 'bt', 'getByteTimeDomainData'); }
  }
  const sendAnalyser = (s) => N.analyser(s.cs.id, s.id, s.fftSize, s.minDecibels, s.maxDecibels, s.smoothing);
  function analyserGet(node, array, T, which, name) {
    const s = state(node);
    if (!(array instanceof T)) throw new TypeError(`Failed to execute '${name}' on 'AnalyserNode': parameter 1 is not of type '${T.name}'.`);
    N.analyserGet(s.cs.id, s.id, which, array);
  }
  iface(AnalyserNode, 'AnalyserNode');

  class ChannelSplitterNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'ChannelSplitterNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const n = o.numberOfOutputs === undefined ? 6 : ulong(o.numberOfOutputs);
      if (n < 1 || n > MAX_CHANNELS) throw fail(`${where}: The number of outputs provided (${n}) is outside the range [1, ${MAX_CHANNELS}].`, 'IndexSizeError');
      ctxState(context, where);
      initNode(this, context, 'splitter', n, 0, {
        inputs: 1, outputs: n, count: n, mode: 'explicit', interp: 'discrete',
        rules: { countFixed: n, modeFixed: 'explicit', interpFixed: 'discrete' },
      }, o, where);
    }
  }
  iface(ChannelSplitterNode, 'ChannelSplitterNode');

  class ChannelMergerNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'ChannelMergerNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      super(TOKEN);
      const o = dict(options);
      const n = o.numberOfInputs === undefined ? 6 : ulong(o.numberOfInputs);
      if (n < 1 || n > MAX_CHANNELS) throw fail(`${where}: The number of inputs provided (${n}) is outside the range [1, ${MAX_CHANNELS}].`, 'IndexSizeError');
      ctxState(context, where);
      initNode(this, context, 'merger', n, 0, {
        inputs: n, outputs: 1, count: 1, mode: 'explicit',
        rules: { countFixed: 1, modeFixed: 'explicit' },
      }, o, where);
    }
  }
  iface(ChannelMergerNode, 'ChannelMergerNode');

  // An element's audio routed into a graph: from now on the element's
  // player sends its PCM to this context instead of the speakers.
  class MediaElementAudioSourceNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'MediaElementAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      super(TOKEN);
      const o = dict(options);
      if (!(o.mediaElement instanceof G.HTMLMediaElement)) throw new TypeError(`${where}: member mediaElement is not of type 'HTMLMediaElement'.`);
      const cs = ctxState(context, where);
      if (cs.offline) throw new TypeError(`${where}: parameter 1 is not of type 'AudioContext'.`);
      if (SOURCES.has(o.mediaElement)) throw fail(`${where}: HTMLMediaElement already connected previously to a different MediaElementSourceNode.`, 'InvalidStateError');
      SOURCES.add(o.mediaElement);
      const s = initNode(this, context, 'external', 0, 0, { inputs: 0, outputs: 1 }, undefined, where);
      s.element = o.mediaElement;
      N.capture(cs.id, s.id, o.mediaElement);
    }
    get mediaElement() { return state(this).element; }
  }
  const SOURCES = new WeakSet();
  iface(MediaElementAudioSourceNode, 'MediaElementAudioSourceNode');

  // A MediaStream's audio in a graph (WebRTC's remote tracks): the first
  // audio track (by id, as the spec says) plays through an internal
  // <audio> element whose player sends its PCM to this context.
  // Plays audio track `track` into the external source node `s` of `cs`.
  function playTrack(cs, s, track) {
    // A MediaStreamAudioDestinationNode's track: its audio comes straight
    // from that node's graph.
    const MST = G.MediaStreamTrack;
    const tap = MST && typeof MST.__tapOf === 'function' ? MST.__tapOf(track) : null;
    if (tap) {
      if (tap.cs.state !== 'closed') N.tap(tap.cs.id, tap.s.id, cs.id, s.id, track.enabled);
      s.tap = tap;
      MST.__watchTap(track, (change, enabled) => {
        if (change === 'ended') N.untap(cs.id, s.id);
        else N.tapEnabled(cs.id, s.id, enabled);
      });
      return;
    }
    const el = G.document.createElement('audio');
    s.element = el;
    N.capture(cs.id, s.id, el);
    el.srcObject = new G.MediaStream([track]);
    const p = el.play();
    if (p && typeof p.catch === 'function') p.catch(() => {});
  }

  class MediaStreamAudioSourceNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'MediaStreamAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      const o = dict(options);
      if (!(typeof G.MediaStream === 'function' && o.mediaStream instanceof G.MediaStream)) throw new TypeError(`${where}: Failed to read the 'mediaStream' property from 'MediaStreamAudioSourceOptions': Required member is undefined.`);
      const tracks = o.mediaStream.getAudioTracks().sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
      if (tracks.length === 0) throw fail(`${where}: MediaStream has no audio track`, 'InvalidStateError');
      super(TOKEN);
      const cs = ctxState(context, where);
      if (cs.offline) throw new TypeError(`${where}: parameter 1 is not of type 'AudioContext'.`);
      const s = initNode(this, context, 'external', 0, 0, { inputs: 0, outputs: 1 }, undefined, where);
      s.stream = o.mediaStream;
      playTrack(cs, s, tracks[0]);
    }
    get mediaStream() { return state(this).stream; }
  }
  iface(MediaStreamAudioSourceNode, 'MediaStreamAudioSourceNode');

  // https://webaudio.github.io/web-audio-api/#MediaStreamTrackAudioSourceNode
  class MediaStreamTrackAudioSourceNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'MediaStreamTrackAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      const o = dict(options);
      if (!(typeof G.MediaStreamTrack === 'function' && o.mediaStreamTrack instanceof G.MediaStreamTrack)) throw new TypeError(`${where}: Failed to read the 'mediaStreamTrack' property from 'MediaStreamTrackAudioSourceOptions': Required member is undefined.`);
      if (o.mediaStreamTrack.kind !== 'audio') throw fail(`${where}: MediaStreamTrack is not an audio track`, 'InvalidStateError');
      super(TOKEN);
      const cs = ctxState(context, where);
      if (cs.offline) throw new TypeError(`${where}: parameter 1 is not of type 'AudioContext'.`);
      const s = initNode(this, context, 'external', 0, 0, { inputs: 0, outputs: 1 }, undefined, where);
      playTrack(cs, s, o.mediaStreamTrack);
    }
  }
  iface(MediaStreamTrackAudioSourceNode, 'MediaStreamTrackAudioSourceNode');

  // https://webaudio.github.io/web-audio-api/#MediaStreamAudioDestinationNode
  // Its input is the audio of its stream's one track (see
  // MediaStreamAudioSourceNode for where that track's audio goes).
  class MediaStreamAudioDestinationNode extends AudioNode {
    constructor(context, options) {
      const where = "Failed to construct 'MediaStreamAudioDestinationNode'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      if (!(context instanceof AudioContext)) throw new TypeError(`${where}: parameter 1 is not of type 'AudioContext'.`);
      const o = dict(options);
      super(TOKEN);
      const s = initNode(this, context, 'streamdest', 0, 0, { inputs: 1, outputs: 0, count: 2, mode: 'explicit' }, o, where);
      const MST = G.MediaStreamTrack, MS = G.MediaStream;
      if (typeof MST !== 'function' || typeof MST.__tapTrack !== 'function' || typeof MS !== 'function') {
        throw fail(`${where}: MediaStream is not supported.`, 'NotSupportedError');
      }
      // The tap keeps this node (and so its graph input) alive as long as
      // the track is. `source()`: a media-process source fed by this node
      // (made once something outside Web Audio plays the track: an RTP
      // sender, a media element), or null.
      const tap = {
        cs: s.cs, s, node: this, sid: undefined,
        source() {
          if (tap.sid === undefined) tap.sid = tap.cs.state === 'closed' ? 0 : N.pushSource(tap.cs.id, tap.s.id);
          return tap.sid || null;
        },
      };
      s.stream = new MS([MST.__tapTrack(tap)]);
    }
    get stream() { return state(this).stream; }
  }
  iface(MediaStreamAudioDestinationNode, 'MediaStreamAudioDestinationNode');

  // ------------------------------------------------------------ ScriptProcessorNode (deprecated)

  class AudioProcessingEvent extends Event {
    constructor(type, eventInitDict) {
      const where = "Failed to construct 'AudioProcessingEvent'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      const o = dict(eventInitDict);
      for (const k of ['inputBuffer', 'outputBuffer']) {
        if (!(o[k] instanceof AudioBuffer)) throw new TypeError(`${where}: member ${k} is not of type 'AudioBuffer'.`);
      }
      if (o.playbackTime === undefined) throw new TypeError(`${where}: required member playbackTime is undefined.`);
      super(type, o);
      S.set(this, { input: o.inputBuffer, output: o.outputBuffer, time: double(o.playbackTime) });
    }
    get playbackTime() { return state(this).time; }
    get inputBuffer() { return state(this).input; }
    get outputBuffer() { return state(this).output; }
  }
  iface(AudioProcessingEvent, 'AudioProcessingEvent');

  const SCRIPT_SIZES = [256, 512, 1024, 2048, 4096, 8192, 16384];

  class ScriptProcessorNode extends AudioNode {
    constructor(token, context, bufferSize, inputs, outputs) {
      if (token !== TOKEN) illegal();
      super(TOKEN);
      const where = "Failed to execute 'createScriptProcessor' on 'BaseAudioContext'";
      const s = initNode(this, context, 'script', bufferSize, inputs * 100 + outputs, {
        inputs: 1, outputs: 1, count: Math.max(inputs, 1), mode: 'explicit',
        rules: { countFixed: Math.max(inputs, 1), countError: 'NotSupportedError', modeFixed: 'explicit', modeError: 'NotSupportedError' },
      }, undefined, where);
      s.bufferSize = bufferSize;
      s.inputChannels = inputs;
      s.outputChannels = outputs;
    }
    get bufferSize() { return state(this).bufferSize; }
  }
  handler(ScriptProcessorNode.prototype, 'audioprocess');
  iface(ScriptProcessorNode, 'ScriptProcessorNode');

  class AudioDestinationNode extends AudioNode {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super(TOKEN);
    }
    get maxChannelCount() { return state(this).maxCount; }
  }
  iface(AudioDestinationNode, 'AudioDestinationNode');

  // ------------------------------------------------------------ PeriodicWave

  class PeriodicWave {
    constructor(context, options) {
      const where = "Failed to construct 'PeriodicWave'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      ctxState(context, where);
      const o = dict(options);
      let real = o.real === undefined ? null : floatSequence(o.real);
      let imag = o.imag === undefined ? null : floatSequence(o.imag);
      if (real && imag && real.length !== imag.length) throw fail(`${where}: real length (${real.length}) and imag length (${imag.length}) must be the same.`, 'IndexSizeError');
      if (real && real.length < 2) throw fail(`${where}: real length (${real.length}) must be at least 2.`, 'IndexSizeError');
      if (imag && imag.length < 2) throw fail(`${where}: imag length (${imag.length}) must be at least 2.`, 'IndexSizeError');
      if (!real && !imag) { real = new Float32Array(2); imag = Float32Array.from([0, 1]); }
      if (!real) real = new Float32Array(imag.length);
      if (!imag) imag = new Float32Array(real.length);
      S.set(this, { id: N.wave(this, real, imag, !o.disableNormalization) });
    }
  }
  iface(PeriodicWave, 'PeriodicWave');

  // ------------------------------------------------------------ AudioListener

  class AudioListener {
    constructor(token, s) {
      if (token !== TOKEN) illegal();
      S.set(this, s);
    }
    get positionX() { return state(this).p[0]; }
    get positionY() { return state(this).p[1]; }
    get positionZ() { return state(this).p[2]; }
    get forwardX() { return state(this).p[3]; }
    get forwardY() { return state(this).p[4]; }
    get forwardZ() { return state(this).p[5]; }
    get upX() { return state(this).p[6]; }
    get upY() { return state(this).p[7]; }
    get upZ() { return state(this).p[8]; }
    setPosition(x, y, z) {
      const s = state(this);
      const c = ['AudioListener', 'setPosition'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      [x, y, z].map((v) => float(v, c)).forEach((v, i) => { s.p[i].value = v; });
    }
    setOrientation(x, y, z, xUp, yUp, zUp) {
      const s = state(this);
      const c = ['AudioListener', 'setOrientation'];
      if (arguments.length < 6) throw new TypeError(what(c) + `6 arguments required, but only ${arguments.length} present.`);
      [x, y, z, xUp, yUp, zUp].map((v) => float(v, c)).forEach((v, i) => { s.p[3 + i].value = v; });
    }
  }
  iface(AudioListener, 'AudioListener');

  // ------------------------------------------------------------ AudioWorklet

  // https://webaudio.github.io/web-audio-api/#AudioWorklet — the scope runs
  // on its own thread (audioworklet.rs); messages cross through the
  // cluster's ports, serialized by workers.js (`__rustomiumClone`).
  const cloneHooks = () => { void G.MessageChannel; return G.__rustomiumClone; };

  function workletPort(ws) {
    if (ws.port) return ws.port;
    const id = N.worklet(ws.cs.id);
    if (id < 0) return null;
    ws.port = cloneHooks().port(id);
    return ws.port;
  }

  class Worklet {
    constructor(token) {
      if (token !== TOKEN) illegal();
    }
    addModule(moduleURL, options) {
      let ws;
      try { ws = state(this); } catch (e) { return Promise.reject(e); }
      const where = "Failed to execute 'addModule' on 'Worklet'";
      if (arguments.length < 1) return Promise.reject(new TypeError(`${where}: 1 argument required, but only 0 present.`));
      let url, credentials;
      try {
        const o = dict(options);
        credentials = o.credentials === undefined ? 'same-origin' : enumValue(o.credentials, ['omit', 'same-origin', 'include'], 'RequestCredentials');
      } catch (e) { return Promise.reject(e); }
      try {
        const base = G.document ? G.document.baseURI : undefined;
        url = new URL(String(moduleURL), base).href;
      } catch (e) {
        return Promise.reject(fail(`${where}: The URL '${String(moduleURL)}' is invalid.`, 'SyntaxError'));
      }
      const cs = ws.cs;
      return new Promise((resolve, reject) => {
        if (!workletPort(ws)) { reject(fail(`${where}: AudioWorklet is not available.`, 'AbortError')); return; }
        const request = ++cs.nextRequest;
        cs.modules.set(request, { resolve, reject });
        if (!N.addModule(cs.id, url, credentials, request)) {
          cs.modules.delete(request);
          reject(fail(`${where}: Unable to load a worklet's module.`, 'AbortError'));
        }
      });
    }
  }
  iface(Worklet, 'Worklet');

  class AudioWorklet extends Worklet {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super(TOKEN);
    }
    get port() { return workletPort(state(this)); }
  }
  iface(AudioWorklet, 'AudioWorklet');

  // AudioParamMap (maplike<DOMString, AudioParam>, read only).
  class AudioParamMap {
    constructor(token, map) {
      if (token !== TOKEN) illegal();
      S.set(this, map);
    }
    get size() { return state(this).size; }
    entries() { return state(this).entries(); }
    keys() { return state(this).keys(); }
    values() { return state(this).values(); }
    forEach(callback, thisArg) {
      const m = state(this);
      if (typeof callback !== 'function') throw new TypeError("Failed to execute 'forEach' on 'AudioParamMap': The callback provided as parameter 1 is not a function.");
      m.forEach((v, k) => callback.call(thisArg, v, k, this));
    }
    get(key) { return state(this).get(String(key)); }
    has(key) { return state(this).has(String(key)); }
  }
  Object.defineProperty(AudioParamMap.prototype, Symbol.iterator, {
    value: AudioParamMap.prototype.entries, writable: true, configurable: true,
  });
  iface(AudioParamMap, 'AudioParamMap');

  // https://webaudio.github.io/web-audio-api/#AudioWorkletNode
  class AudioWorkletNode extends AudioNode {
    constructor(context, name, options) {
      const where = "Failed to construct 'AudioWorkletNode'";
      if (!new.target) throw new TypeError(`${where}: Please use the 'new' operator.`);
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      const cs = ctxState(context, where);
      const nodeName = String(name);
      const o = dict(options, null);
      // The dictionary, converted (members in WebIDL order; absent members
      // without a default stay absent).
      const opts = {};
      if (o.channelCount !== undefined) opts.channelCount = enforceUlong(o.channelCount, null);
      if (o.channelCountMode !== undefined) opts.channelCountMode = enumValue(o.channelCountMode, MODES, 'ChannelCountMode');
      if (o.channelInterpretation !== undefined) opts.channelInterpretation = enumValue(o.channelInterpretation, INTERPS, 'ChannelInterpretation');
      opts.numberOfInputs = o.numberOfInputs === undefined ? 1 : ulong(o.numberOfInputs);
      opts.numberOfOutputs = o.numberOfOutputs === undefined ? 1 : ulong(o.numberOfOutputs);
      if (o.outputChannelCount !== undefined) {
        const v = o.outputChannelCount;
        if (v === null || typeof v !== 'object' || typeof v[Symbol.iterator] !== 'function') throw new TypeError(`${where}: The provided value cannot be converted to a sequence.`);
        opts.outputChannelCount = Array.from(v, (x) => enforceUlong(x, null));
      }
      if (o.parameterData !== undefined) {
        const v = o.parameterData;
        if (v === null || (typeof v !== 'object' && typeof v !== 'function')) throw new TypeError(`${where}: The provided value is not of type 'record<DOMString, double>'.`);
        const rec = {};
        for (const k of Reflect.ownKeys(v)) {
          if (typeof k !== 'string') continue;
          const d = Object.getOwnPropertyDescriptor(v, k);
          if (!d || !d.enumerable) continue;
          rec[k] = double(v[k], null);
        }
        opts.parameterData = rec;
      }
      if (o.processorOptions !== undefined) {
        const v = o.processorOptions;
        if (v === null || (typeof v !== 'object' && typeof v !== 'function')) throw new TypeError(`${where}: The provided value is not of type 'object'.`);
        opts.processorOptions = v;
      }
      const reg = cs.processors && cs.processors.get(nodeName);
      if (!reg) throw fail(`${where}: AudioWorkletNode cannot be created: The node name '${nodeName}' is not defined in AudioWorkletGlobalScope.`, 'InvalidStateError');
      const nIn = opts.numberOfInputs, nOut = opts.numberOfOutputs;
      if (nIn === 0 && nOut === 0) throw fail(`${where}: AudioWorkletNode cannot be created: number of inputs and number of outputs cannot be both zero.`, 'NotSupportedError');
      if (nIn > 32 || nOut > 32) throw fail(`${where}: AudioWorkletNode cannot be created: too many inputs or outputs (at most 32).`, 'NotSupportedError');
      if (opts.outputChannelCount !== undefined) {
        for (const c of opts.outputChannelCount) {
          if (c === 0 || c > MAX_CHANNELS) throw fail(`${where}: AudioWorkletNode cannot be created: The channel count provided (${c}) is outside the range [1, ${MAX_CHANNELS}].`, 'NotSupportedError');
        }
        if (opts.outputChannelCount.length !== nOut) throw fail(`${where}: AudioWorkletNode cannot be created: Length of specified |outputChannelCount| (${opts.outputChannelCount.length}) does not match the given number of outputs (${nOut}).`, 'IndexSizeError');
      }
      // The channel options, checked before anything is created.
      const probe = { rules: {} };
      if (opts.channelCount !== undefined) setCount(probe, opts.channelCount, where);
      if (opts.channelCountMode !== undefined) setMode(probe, opts.channelCountMode, where);
      // The options travel to the scope (DataCloneError here).
      const [record] = cloneHooks().serialize(opts, []);
      super(TOKEN);
      if (!workletPort(cs.workletState())) throw fail(`${where}: AudioWorklet is not available.`, 'InvalidStateError');
      const info = N.workletNode(cs.id, this, nodeName, nIn, nOut, opts.outputChannelCount === undefined ? null : opts.outputChannelCount,
        reg.map((d) => [d[1], d[2], d[3], d[4] === 'k-rate']), record);
      if (!info) throw fail(`${where}: AudioWorkletNode cannot be created.`, 'InvalidStateError');
      const portId = info[1];
      const nodeId = info[0];
      Promise.resolve().then(() => N.workletStart(cs.id, nodeId));
      const made = [info[0]];
      for (let i = 2; i < info.length; i++) made.push(info[i]);
      const s = initNode(this, context, 'worklet', 0, 0, { inputs: nIn, outputs: nOut }, opts, where, made);
      s.port = cloneHooks().port(portId);
      const map = new Map();
      reg.forEach((d, i) => { map.set(d[0], makeParam(cs, made, 1 + i * 5, this, d[0])); });
      s.paramMap = new AudioParamMap(TOKEN, map);
      if (opts.parameterData) {
        for (const k of Object.keys(opts.parameterData)) {
          const p = map.get(k);
          if (p) N.pinit(cs.id, state(p).id, Math.fround(opts.parameterData[k]));
        }
      }
    }
    get parameters() { return state(this).paramMap; }
    get port() { return state(this).port; }
  }
  handler(AudioWorkletNode.prototype, 'processorerror');
  iface(AudioWorkletNode, 'AudioWorkletNode');

  // ------------------------------------------------------------ contexts

  class BaseAudioContext extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
    get destination() { return state(this).destination; }
    get sampleRate() { return state(this).sampleRate; }
    get currentTime() { return N.time(state(this).id); }
    get listener() { return state(this).listener; }
    get state() { return state(this).state; }
    get audioWorklet() {
      const cs = state(this);
      if (!cs.audioWorklet) {
        cs.audioWorklet = new AudioWorklet(TOKEN);
        S.set(cs.audioWorklet, cs.workletState());
      }
      return cs.audioWorklet;
    }
    createBuffer(numberOfChannels, length, sampleRate) {
      state(this);
      const c = ['BaseAudioContext', 'createBuffer'];
      if (arguments.length < 3) throw new TypeError(what(c) + `3 arguments required, but only ${arguments.length} present.`);
      return new AudioBuffer({ numberOfChannels: ulong(numberOfChannels), length: ulong(length), sampleRate: float(sampleRate, c) });
    }
    decodeAudioData(audioData, successCallback, errorCallback) {
      const s = state(this);
      const ok = typeof successCallback === 'function' ? successCallback : null;
      const err = typeof errorCallback === 'function' ? errorCallback : null;
      if (!(audioData instanceof ArrayBuffer)) {
        return Promise.reject(new TypeError("Failed to execute 'decodeAudioData' on 'BaseAudioContext': parameter 1 is not of type 'ArrayBuffer'."));
      }
      let bytes;
      try {
        // The buffer is detached (spec: "transfer" it to the decoder).
        bytes = audioData.transfer ? audioData.transfer() : audioData.slice(0);
      } catch (e) {
        const error = fail("Failed to execute 'decodeAudioData' on 'BaseAudioContext': Cannot decode detached ArrayBuffer", 'DataCloneError');
        if (err) queueMicrotask(() => err(error));
        return Promise.reject(error);
      }
      return new Promise((resolve, reject) => {
        const request = ++s.nextRequest;
        s.decodes.set(request, { resolve, reject, ok, err });
        if (!N.decode(s.id, bytes, request)) {
          s.decodes.delete(request);
          const error = fail('Unable to decode audio data', 'EncodingError');
          if (err) err(error);
          reject(error);
        }
      });
    }
    createBufferSource() { return new AudioBufferSourceNode(this); }
    createConstantSource() { return new ConstantSourceNode(this); }
    createGain() { return new GainNode(this); }
    createDelay(maxDelayTime = 1) { return new DelayNode(this, { maxDelayTime }); }
    createBiquadFilter() { return new BiquadFilterNode(this); }
    createIIRFilter(feedforward, feedback) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'createIIRFilter' on 'BaseAudioContext': 2 arguments required, but only ${arguments.length} present.`);
      return new IIRFilterNode(this, { feedforward, feedback });
    }
    createWaveShaper() { return new WaveShaperNode(this); }
    createPanner() { return new PannerNode(this); }
    createStereoPanner() { return new StereoPannerNode(this); }
    createConvolver() { return new ConvolverNode(this); }
    createDynamicsCompressor() { return new DynamicsCompressorNode(this); }
    createAnalyser() { return new AnalyserNode(this); }
    createChannelSplitter(numberOfOutputs = 6) { return new ChannelSplitterNode(this, { numberOfOutputs }); }
    createChannelMerger(numberOfInputs = 6) { return new ChannelMergerNode(this, { numberOfInputs }); }
    createOscillator() { return new OscillatorNode(this); }
    createScriptProcessor(bufferSize = 0, numberOfInputChannels = 2, numberOfOutputChannels = 2) {
      const where = "Failed to execute 'createScriptProcessor' on 'BaseAudioContext'";
      let size = ulong(bufferSize);
      const inputs = ulong(numberOfInputChannels), outputs = ulong(numberOfOutputChannels);
      if (size === 0) size = 1024;
      if (!SCRIPT_SIZES.includes(size)) throw fail(`${where}: buffer size (${size}) must be 0 or a power of two between 256 and 16384.`, 'IndexSizeError');
      if (inputs === 0 && outputs === 0) throw fail(`${where}: number of input channels and output channels cannot both be zero.`, 'IndexSizeError');
      if (inputs > MAX_CHANNELS) throw fail(`${where}: number of input channels (${inputs}) exceeds maximum (${MAX_CHANNELS}).`, 'IndexSizeError');
      if (outputs > MAX_CHANNELS) throw fail(`${where}: number of output channels (${outputs}) exceeds maximum (${MAX_CHANNELS}).`, 'IndexSizeError');
      return new ScriptProcessorNode(TOKEN, this, size, inputs, outputs);
    }
    createPeriodicWave(real, imag, constraints) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'createPeriodicWave' on 'BaseAudioContext': 2 arguments required, but only ${arguments.length} present.`);
      const o = dict(constraints);
      return new PeriodicWave(this, { real, imag, disableNormalization: !!o.disableNormalization });
    }
  }
  handler(BaseAudioContext.prototype, 'statechange');
  iface(BaseAudioContext, 'BaseAudioContext');

  // Sets up the context state behind `ctx`.
  function initContext(ctx, offline, rate, channels, length) {
    const info = N.ctx(ctx, offline, rate, channels, length);
    if (!info) {
      throw fail(offline
        ? `Failed to construct 'OfflineAudioContext': cannot allocate ${length} frames of ${channels} channels.`
        : "Failed to construct 'AudioContext': too many AudioContexts are open; close() unused ones.", 'NotSupportedError');
    }
    const cs = {
      id: info[0], offline, sampleRate: rate, length, state: 'suspended',
      nextRequest: 0, decodes: new Map(), resumes: [], suspends: [], closes: [],
      offlineSuspends: new Map(), rendering: null, started: false, wantRunning: false,
      processors: new Map(), modules: new Map(), worklet: null,
    };
    cs.workletState = () => cs.worklet || (cs.worklet = { cs, port: null });
    S.set(ctx, cs);
    const dest = new AudioDestinationNode(TOKEN);
    S.set(dest, {
      context: ctx, cs, id: info[1], inputs: 1, outputs: 0, count: channels, mode: 'explicit', interp: 'speakers',
      maxCount: channels,
      rules: offline ? { countFixed: channels, countError: 'IndexSizeError' } : { countMax: channels, countMaxError: 'IndexSizeError' },
      params: {},
    });
    cs.destination = dest;
    const p = [];
    for (let i = 0; i < 9; i++) p.push(makeParam(cs, info, 2 + i * 5, ctx, 'listener'));
    cs.listener = new AudioListener(TOKEN, { p });
    return cs;
  }

  const setState = (ctx, cs, st) => {
    if (cs.state === st) return;
    cs.state = st;
    fire(ctx, new Event('statechange'));
  };

  // Starts a real-time context the page asked to run, when the autoplay
  // policy allows it.
  function autoResume(cs) {
    if (cs.offline || cs.state === 'closed') return;
    if (cs.wantRunning && cs.state !== 'running' && N.autoplay()) { cs.startSent = true; N.state(cs.id, 'resume'); }
  }

  const LATENCY = ['balanced', 'interactive', 'playback'];

  // https://webaudio.github.io/web-audio-api/#AudioSinkInfo
  class AudioSinkInfo {
    constructor(token, type) {
      if (token !== TOKEN) illegal();
      S.set(this, { type });
    }
    get type() { return state(this).type; }
  }
  iface(AudioSinkInfo, 'AudioSinkInfo');
  // `(DOMString or AudioSinkOptions)`: a string, or `{type: 'none'}`.
  const sinkArg = (v, where) => {
    if (v !== null && typeof v === 'object') {
      if (v.type === undefined) throw new TypeError(`${where}: Failed to read the 'type' property from 'AudioSinkOptions': Required member is undefined.`);
      return { type: enumValue(v.type, ['none'], 'AudioSinkType') };
    }
    return String(v);
  };
  // Whether `id` names an audio output the page may use ('' is the
  // default one); every listed output is the system's default device.
  const validSink = (id) => {
    if (id === '') return Promise.resolve(true);
    const md = G.navigator && G.navigator.mediaDevices;
    if (!md) return Promise.resolve(false);
    return md.enumerateDevices().then((list) => list.some((d) => d.kind === 'audiooutput' && d.deviceId === id), () => false);
  };

  class AudioContext extends BaseAudioContext {
    constructor(contextOptions) {
      if (!new.target) throw new TypeError("Failed to construct 'AudioContext': Please use the 'new' operator.");
      super(TOKEN);
      const o = dict(contextOptions);
      if (o.latencyHint !== undefined && typeof o.latencyHint !== 'number') enumValue(o.latencyHint, LATENCY, 'AudioContextLatencyCategory');
      if (typeof o.latencyHint === 'number') double(o.latencyHint);
      let rate = 48000;
      if (o.sampleRate !== undefined) {
        rate = float(o.sampleRate);
        checkRate(rate, "Failed to construct 'AudioContext'");
      }
      const sink = o.sinkId === undefined ? '' : sinkArg(o.sinkId, "Failed to construct 'AudioContext'");
      const cs = initContext(this, false, rate, 2, 0);
      cs.latencyHint = o.latencyHint;
      cs.sinkId = '';
      cs.sinkPending = new Set();
      if (typeof sink === 'object') {
        cs.sinkId = new AudioSinkInfo(TOKEN, sink.type);
        N.sinkMuted(cs.id, true);
      } else if (sink !== '') {
        // Checked against the device list; an unknown device leaves the
        // default output and fires `error`.
        cs.sinkId = sink;
        validSink(sink).then((ok) => {
          if (ok || cs.sinkId !== sink) return;
          cs.sinkId = '';
          fire(this, new Event('error'));
        });
      }
      // Autoplay: starts only with a gesture (or an allowed site).
      cs.wantRunning = true;
      if (N.autoplay()) { cs.startSent = true; N.state(cs.id, 'resume'); }
    }
    get baseLatency() { state(this); return 256 / this.sampleRate; }
    get outputLatency() { const s = state(this); return s.state === 'running' ? N.latency(s.id) : 0; }
    get sinkId() { return state(this).sinkId; }
    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-setsinkid
    setSinkId(sinkId) {
      const where = "Failed to execute 'setSinkId' on 'AudioContext'";
      let s, v;
      try {
        s = state(this);
        if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
        v = sinkArg(sinkId, where);
      } catch (e) {
        return Promise.reject(e);
      }
      if (s.state === 'closed' || s.closing) return Promise.reject(fail(`${where}: The AudioContext is closed.`, 'InvalidStateError'));
      const cur = s.sinkId;
      if (typeof v === 'string' ? v === cur : (typeof cur === 'object' && cur.type === v.type)) return Promise.resolve();
      return new Promise((resolve, reject) => {
        const entry = { resolve, reject };
        s.sinkPending.add(entry);
        const run = (ok) => {
          if (!s.sinkPending.delete(entry)) return;
          if (s.state === 'closed' || s.closing) { reject(fail(`${where}: The AudioContext is closed.`, 'InvalidStateError')); return; }
          if (!ok) { reject(fail(`${where}: Requested device not found.`, 'NotFoundError')); return; }
          // The rendering pauses while the sink changes.
          const wasRunning = s.state === 'running';
          if (wasRunning) setState(this, s, 'suspended');
          s.sinkId = typeof v === 'string' ? v : new AudioSinkInfo(TOKEN, v.type);
          N.sinkMuted(s.id, typeof v !== 'string');
          resolve();
          setTimeout(() => {
            if (s.state === 'closed') return;
            fire(this, new Event('sinkchange'));
            if (wasRunning && s.state === 'suspended' && s.wantRunning) setState(this, s, 'running');
          }, 0);
        };
        if (typeof v === 'string') validSink(v).then(run);
        else setTimeout(() => run(true), 0);
      });
    }
    getOutputTimestamp() {
      const s = state(this);
      if (s.state !== 'running') return { contextTime: 0, performanceTime: 0 };
      const t = N.time(s.id);
      const lat = N.latency(s.id);
      return { contextTime: Math.max(0, t - lat), performanceTime: Math.max(0, G.performance.now() - lat * 1000) };
    }
    resume() {
      const s = state(this);
      if (s.state === 'closed') return Promise.reject(fail("Failed to execute 'resume' on 'AudioContext': Cannot resume a closed AudioContext.", 'InvalidStateError'));
      s.wantRunning = true;
      if (s.state === 'running' && !s.suspending) return Promise.resolve();
      return new Promise((resolve, reject) => {
        s.resumes.push({ resolve, reject });
        if (N.autoplay()) { s.resumeSent = true; N.state(s.id, 'resume'); }
      });
    }
    suspend() {
      const s = state(this);
      if (s.state === 'closed') return Promise.reject(fail("Failed to execute 'suspend' on 'AudioContext': Cannot suspend a closed AudioContext.", 'InvalidStateError'));
      s.wantRunning = false;
      // A resume on its way runs first (the context starts, then stops).
      const starting = (s.resumes.length > 0 && s.resumeSent) || !!s.startSent;
      if (s.state === 'suspended' && !starting) return Promise.resolve();
      return new Promise((resolve) => {
        s.suspends.push(resolve);
        s.suspending = true;
        if (starting) s.suspendAfterResume = true;
        else N.state(s.id, 'suspend');
      });
    }
    close() {
      const s = state(this);
      if (s.state === 'closed' || s.closing) return Promise.reject(fail("Failed to execute 'close' on 'AudioContext': Cannot close a closed AudioContext.", 'InvalidStateError'));
      s.closing = true;
      return new Promise((resolve) => {
        s.closes.push(resolve);
        N.state(s.id, 'close');
      });
    }
    createMediaElementSource(mediaElement) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaElementSource' on 'AudioContext': 1 argument required, but only 0 present.");
      return new MediaElementAudioSourceNode(this, { mediaElement });
    }
    createMediaStreamSource(mediaStream) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaStreamSource' on 'AudioContext': 1 argument required, but only 0 present.");
      if (!(typeof G.MediaStream === 'function' && mediaStream instanceof G.MediaStream)) throw new TypeError("Failed to execute 'createMediaStreamSource' on 'AudioContext': parameter 1 is not of type 'MediaStream'.");
      return new MediaStreamAudioSourceNode(this, { mediaStream });
    }
    createMediaStreamTrackSource(mediaStreamTrack) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaStreamTrackSource' on 'AudioContext': 1 argument required, but only 0 present.");
      return new MediaStreamTrackAudioSourceNode(this, { mediaStreamTrack });
    }
    createMediaStreamDestination(options) { return new MediaStreamAudioDestinationNode(this, options); }
  }
  handler(AudioContext.prototype, 'sinkchange');
  handler(AudioContext.prototype, 'error');
  iface(AudioContext, 'AudioContext');
  // [SecureContext] members.
  if (G.isSecureContext === false) {
    for (const k of ['sinkId', 'setSinkId']) delete AudioContext.prototype[k];
  }
  global('webkitAudioContext', AudioContext);

  class OfflineAudioContext extends BaseAudioContext {
    constructor(contextOptions, length, sampleRate) {
      const where = "Failed to construct 'OfflineAudioContext'";
      if (!new.target) throw new TypeError(`${where}: Please use the 'new' operator.`);
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      let channels, len, rate;
      if (arguments.length >= 3 || typeof contextOptions !== 'object' || contextOptions === null) {
        if (arguments.length < 3) throw new TypeError(`${where}: 3 arguments required, but only ${arguments.length} present.`);
        channels = ulong(contextOptions);
        len = ulong(length);
        rate = float(sampleRate);
      } else {
        const o = contextOptions;
        if (o.length === undefined) throw new TypeError(`${where}: required member length is undefined.`);
        if (o.sampleRate === undefined) throw new TypeError(`${where}: required member sampleRate is undefined.`);
        channels = o.numberOfChannels === undefined ? 1 : ulong(o.numberOfChannels);
        len = ulong(o.length);
        rate = float(o.sampleRate);
      }
      if (channels < 1 || channels > MAX_CHANNELS) throw fail(`${where}: The number of channels provided (${channels}) is outside the range [1, ${MAX_CHANNELS}].`, 'NotSupportedError');
      if (len < 1) throw fail(`${where}: The number of frames provided (${len}) is less than the minimum bound (1).`, 'NotSupportedError');
      checkRate(rate, where);
      super(TOKEN);
      initContext(this, true, rate, channels, len);
    }
    get length() { return state(this).length; }
    startRendering() {
      const s = state(this);
      if (s.started) return Promise.reject(fail("Failed to execute 'startRendering' on 'OfflineAudioContext': cannot call startRendering more than once", 'InvalidStateError'));
      s.started = true;
      return new Promise((resolve, reject) => {
        s.rendering = { resolve, reject };
        if (!N.render(s.id)) {
          s.rendering = null;
          reject(fail('Rendering failed.', 'InvalidStateError'));
          return;
        }
        queueMicrotask(() => { if (s.state === 'suspended') setState(this, s, 'running'); });
      });
    }
    resume() {
      const s = state(this);
      if (!s.started) return Promise.reject(fail("Failed to execute 'resume' on 'OfflineAudioContext': cannot resume an offline context that has not started", 'InvalidStateError'));
      if (s.state === 'closed') return Promise.reject(fail("Failed to execute 'resume' on 'OfflineAudioContext': cannot resume a closed offline context", 'InvalidStateError'));
      if (s.state === 'running') return Promise.resolve();
      return new Promise((resolve) => {
        N.resumeOffline(s.id);
        setState(this, s, 'running');
        resolve();
      });
    }
    suspend(suspendTime) {
      const s = state(this);
      const c = ['OfflineAudioContext', 'suspend'];
      if (arguments.length < 1) return Promise.reject(new TypeError(what(c) + '1 argument required, but only 0 present.'));
      let t;
      try { t = double(suspendTime, c); } catch (e) { return Promise.reject(e); }
      if (t < 0) return Promise.reject(fail(what(c) + `negative suspend time (${t}) is not allowed`, 'InvalidStateError'));
      if (s.state === 'closed') return Promise.reject(fail(what(c) + 'the rendering is already finished', 'InvalidStateError'));
      let frame = Math.floor(t * s.sampleRate);
      frame -= frame % 128;
      if (t * s.sampleRate >= s.length) return Promise.reject(fail(what(c) + `cannot schedule a suspend at frame ${frame} (${t} seconds) because it is greater than or equal to the total render duration of ${s.length} frames`, 'InvalidStateError'));
      if (s.offlineSuspends.has(frame)) return Promise.reject(fail(what(c) + `cannot schedule more than one suspend at frame ${frame} (${t} seconds)`, 'InvalidStateError'));
      if (!N.suspendAt(s.id, frame)) return Promise.reject(fail(what(c) + `cannot schedule a suspend at frame ${frame} (${t} seconds) because it is earlier than the current frame`, 'InvalidStateError'));
      return new Promise((resolve) => { s.offlineSuspends.set(frame, resolve); });
    }
  }
  handler(OfflineAudioContext.prototype, 'complete');
  iface(OfflineAudioContext, 'OfflineAudioContext');

  class OfflineAudioCompletionEvent extends Event {
    constructor(type, eventInitDict) {
      const where = "Failed to construct 'OfflineAudioCompletionEvent'";
      if (arguments.length < 2) throw new TypeError(`${where}: 2 arguments required, but only ${arguments.length} present.`);
      const o = dict(eventInitDict);
      if (!(o.renderedBuffer instanceof AudioBuffer)) throw new TypeError(`${where}: member renderedBuffer is not of type 'AudioBuffer'.`);
      super(type, o);
      S.set(this, { buffer: o.renderedBuffer });
    }
    get renderedBuffer() { return state(this).buffer; }
  }
  iface(OfflineAudioCompletionEvent, 'OfflineAudioCompletionEvent');

  // ------------------------------------------------------------ engine events

  N.hook((kind, ctx, a, b, c, d, e) => {
    const s = S.get(ctx);
    if (!s) return;
    switch (kind) {
      case 'ended': {
        if (a) fire(a, new Event('ended'));
        break;
      }
      case 'state': {
        if (a === 'running') {
          s.resumeSent = false;
          s.startSent = false;
          if (!s.suspendAfterResume) s.suspending = false;
          if (s.state !== 'closed') setState(ctx, s, 'running');
          for (const r of s.resumes.splice(0)) r.resolve();
          if (s.suspendAfterResume) { s.suspendAfterResume = false; N.state(s.id, 'suspend'); }
        } else if (a === 'suspended') {
          s.suspending = false;
          if (s.state !== 'closed') setState(ctx, s, 'suspended');
          for (const r of s.suspends.splice(0)) r();
        } else if (a === 'closed') {
          setState(ctx, s, 'closed');
          for (const r of s.suspends.splice(0)) r();
          for (const r of s.resumes.splice(0)) r.reject(fail('The AudioContext was closed.', 'InvalidStateError'));
          if (s.sinkPending) {
            for (const r of Array.from(s.sinkPending)) r.reject(fail('The AudioContext was closed.', 'InvalidStateError'));
            s.sinkPending.clear();
          }
          for (const r of s.closes.splice(0)) r();
        }
        break;
      }
      case 'audioprocess': {
        const ns = a && S.get(a);
        if (!ns) break;
        const input = b.length ? bufferFrom(b, s.sampleRate) : new AudioBuffer({ length: ns.bufferSize, sampleRate: s.sampleRate });
        const output = new AudioBuffer({ numberOfChannels: Math.max(ns.outputChannels, 1), length: ns.bufferSize, sampleRate: s.sampleRate });
        fire(a, new AudioProcessingEvent('audioprocess', { inputBuffer: input, outputBuffer: output, playbackTime: c }));
        N.scriptOutput(s.id, ns.id, state(output).channels);
        break;
      }
      case 'suspended': {
        setState(ctx, s, 'suspended');
        const r = s.offlineSuspends.get(a);
        s.offlineSuspends.delete(a);
        if (r) r();
        break;
      }
      case 'complete': {
        const buffer = bufferFrom(a, s.sampleRate);
        const r = s.rendering;
        s.rendering = null;
        // The promise settles first, then the state changes (spec order).
        if (r) r.resolve(buffer);
        queueMicrotask(() => {
          setState(ctx, s, 'closed');
          fire(ctx, new OfflineAudioCompletionEvent('complete', { renderedBuffer: buffer }));
        });
        break;
      }
      case 'registered': {
        s.processors.set(a, Array.from(b, (d) => [d[0], d[1], d[2], d[3], d[4] ? 'k-rate' : 'a-rate']));
        break;
      }
      case 'module': {
        const r = s.modules.get(a);
        s.modules.delete(a);
        if (!r) break;
        if (b === null) { r.resolve(); break; }
        const C = { SyntaxError, TypeError, RangeError, ReferenceError, EvalError, URIError }[b];
        r.reject(C ? new C(c) : b === 'Error' ? new Error(c) : fail(c, b));
        break;
      }
      case 'processorerror': {
        if (a) fire(a, new G.ErrorEvent('processorerror', { message: b, filename: c, lineno: d, colno: e }));
        break;
      }
      case 'decoded': {
        const r = s.decodes.get(a);
        s.decodes.delete(a);
        if (!r) break;
        if (b) {
          const buffer = bufferFrom(b, s.sampleRate);
          if (r.ok) { try { r.ok.call(undefined, buffer); } catch (e) { G.reportError ? G.reportError(e) : 0; } }
          r.resolve(buffer);
        } else {
          const error = fail(`Unable to decode audio data${d ? ': ' + d : ''}`, 'EncodingError');
          if (r.err) { try { r.err.call(undefined, error); } catch (e) { G.reportError ? G.reportError(e) : 0; } }
          r.reject(error);
        }
        break;
      }
    }
  });
})
