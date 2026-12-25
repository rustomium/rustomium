// Frames (see frames.rs): `postMessage` with the structured clone
// algorithm, `MessageEvent`, `structuredClone`, and the cross-origin
// `WindowProxy` / `Location` wrappers handed to scripts for windows of
// another origin. Runs once per window realm.
(function (N) {
  'use strict';
  const G = globalThis;
  const fail = (msg, name) => new DOMException(msg, name);
  const { def } = N.shared;
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const setTimeoutOrig = G.setTimeout;
  void setTimeoutOrig;

  // ------------------------------------------------------------ structured clone

  const toStr = Object.prototype.toString;
  const abSlice = ArrayBuffer.prototype.slice;
  const taTag = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), Symbol.toStringTag).get;
  const TYPED = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array',
    'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array'];

  // The stack an error or DOMException keeps (its `stack` accessor's;
  // else an own data property's), carried by clones.
  function stackOf(value) {
    const s = N.errorStack(value);
    if (s !== undefined) return s;
    const d = Object.getOwnPropertyDescriptor(value, 'stack');
    return d && typeof d.value === 'string' ? d.value : undefined;
  }

  // A realm-neutral record of `value` (nested arrays of primitives).
  function serialize(value, memory) {
    const t = typeof value;
    if (value === null || t === 'undefined' || t === 'boolean' || t === 'number' || t === 'string' || t === 'bigint') {
      return ['p', value];
    }
    if (t === 'symbol') throw fail('Symbol values cannot be cloned.', 'DataCloneError');
    if (memory.has(value)) {
      const m = memory.get(value);
      return Array.isArray(m) ? m : ['ref', m];
    }
    const id = memory.size;
    memory.set(value, id);
    if (t === 'function') throw fail('A function could not be cloned.', 'DataCloneError');
    const tag = toStr.call(value);
    if (ArrayBuffer.isView(value)) {
      const name = taTag.call(value);
      if (name && TYPED.includes(name)) {
        return ['ta', id, name, serialize(value.buffer, memory), value.byteOffset, value.length];
      }
      return ['dv', id, serialize(value.buffer, memory), value.byteOffset, value.byteLength];
    }
    switch (tag) {
      case '[object ArrayBuffer]':
        return ['ab', id, Array.from(new Uint8Array(abSlice.call(value, 0)))];
      case '[object Date]':
        return ['d', id, Date.prototype.getTime.call(value)];
      case '[object RegExp]':
        return ['r', id, value.source, value.flags];
      case '[object Boolean]':
        return ['B', id, Boolean.prototype.valueOf.call(value)];
      case '[object Number]':
        return ['N', id, Number.prototype.valueOf.call(value)];
      case '[object String]':
        return ['S', id, String.prototype.valueOf.call(value)];
      case '[object Map]': {
        const entries = [];
        Map.prototype.forEach.call(value, (v, k) => entries.push([k, v]));
        return ['m', id, entries.map(([k, v]) => [serialize(k, memory), serialize(v, memory)])];
      }
      case '[object Set]': {
        const items = [];
        Set.prototype.forEach.call(value, (v) => items.push(v));
        return ['s', id, items.map((v) => serialize(v, memory))];
      }
      case '[object Error]':
        return ['e', id, String(value.name), String(value.message), stackOf(value)];
      case '[object Array]': {
        const out = [];
        for (const k of Object.keys(value)) out.push([k, serialize(value[k], memory)]);
        return ['a', id, value.length, out];
      }
      case '[object Object]': {
        if (N.isDOMException(value)) return ['x', id, value.message, value.name, stackOf(value)];
        const out = [];
        for (const k of Object.keys(value)) out.push([k, serialize(value[k], memory)]);
        return ['o', id, out];
      }
      default: {
        if (N.isDOMException(value)) return ['x', id, value.message, value.name, stackOf(value)];
        const geo = N.shared.geometry.serialize(value);
        if (geo) return ['geo', id, geo[0], geo.slice(1)];
        const sealed = G.__rustomiumCryptoClone && G.__rustomiumCryptoClone.serialize(value);
        if (sealed) return ['cryptokey', id, sealed];
        // FileSystemHandle (fs.js's clone hook; none exists before it ran).
        const fsh = G.__rustomiumFsClone && G.__rustomiumFsClone.serialize(value);
        if (fsh) return ['fsh', id, fsh];
        // ImageData / ImageBitmap (the canvas.js clone hook, once loaded).
        // (No ImageData exists before the canvas prelude is loaded.)
        const canvas = G.__rustomiumCanvasClone;
        const f = canvas && canvas.serialize(value, false);
        if (f) return [f[0], id, ...f.slice(1)];
        throw fail(tag.slice(8, -1) + ' object could not be cloned.', 'DataCloneError');
      }
    }
  }

  // Rebuilds a record in this realm.
  function deserialize(rec, memory) {
    const kind = rec[0];
    if (kind === 'p') return rec[1];
    if (kind === 'xport') return memory.get('ports')[rec[1]];
    if (kind === 'ref') return memory.get(rec[1]);
    const id = rec[1];
    let out;
    switch (kind) {
      case 'ab':
        out = new Uint8Array(rec[2]).buffer;
        break;
      case 'ta': {
        const buf = deserialize(rec[3], memory);
        out = new G[rec[2]](buf, rec[4], rec[5]);
        break;
      }
      case 'dv':
        out = new DataView(deserialize(rec[2], memory), rec[3], rec[4]);
        break;
      case 'd':
        out = new Date(rec[2]);
        break;
      case 'r':
        out = new RegExp(rec[2], rec[3]);
        break;
      case 'B':
        out = Object(Boolean(rec[2]));
        break;
      case 'N':
        out = Object(Number(rec[2]));
        break;
      case 'S':
        out = Object(String(rec[2]));
        break;
      case 'e': {
        const C = { EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError }[rec[2]] || Error;
        out = new C(rec[3]);
        N.setErrorStack(out, rec[4]);
        break;
      }
      case 'x':
        out = new DOMException(rec[2], rec[3]);
        N.setErrorStack(out, rec[4]);
        break;
      case 'geo':
        out = N.shared.geometry.deserialize(rec[2], rec[3]);
        break;
      case 'cryptokey':
        out = G.__rustomiumCryptoClone.deserialize(rec[2]);
        break;
      case 'fsh':
        void G.FileSystemHandle; // Loads fs.js.
        if (!G.__rustomiumFsClone) throw fail('FileSystemHandle could not be cloned.', 'DataCloneError');
        out = G.__rustomiumFsClone.deserialize(rec[2]);
        break;
      case 'imgdata':
      case 'imgbmp':
        void G.ImageData;
        out = G.__rustomiumCanvasClone.deserialize(kind, rec.slice(2));
        break;
      case 'm':
        out = new Map();
        memory.set(id, out);
        for (const [k, v] of rec[2]) out.set(deserialize(k, memory), deserialize(v, memory));
        return out;
      case 's':
        out = new Set();
        memory.set(id, out);
        for (const v of rec[2]) out.add(deserialize(v, memory));
        return out;
      case 'a':
        out = new Array(rec[2]);
        memory.set(id, out);
        for (const [k, v] of rec[3]) out[k] = deserialize(v, memory);
        return out;
      case 'o':
        out = {};
        memory.set(id, out);
        for (const [k, v] of rec[2]) out[k] = deserialize(v, memory);
        return out;
      default:
        throw fail('Invalid serialized data.', 'DataCloneError');
    }
    memory.set(id, out);
    return out;
  }

  global('structuredClone', function structuredClone(value, options) {
    if (arguments.length < 1) throw new TypeError("Failed to execute 'structuredClone': 1 argument required");
    // A transfer list needs the messaging prelude (workers.js, loaded on
    // first use of its globals), which wraps this function.
    if (options !== undefined && options !== null && typeof options === 'object' && options.transfer !== undefined) {
      void G.MessageChannel;
      if (G.structuredClone !== structuredClone) return G.structuredClone(value, options);
    }
    return deserialize(serialize(value, new Map()), new Map());
  });

  // ------------------------------------------------------------ MessageEvent

  class MessageEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'MessageEvent': 1 argument required");
      init = init || {};
      super(type, init);
      const fields = {
        data: init.data === undefined ? null : init.data,
        origin: init.origin === undefined ? '' : String(init.origin),
        lastEventId: init.lastEventId === undefined ? '' : String(init.lastEventId),
        source: init.source === undefined ? null : init.source,
        ports: Object.freeze(Array.from(init.ports || [])),
      };
      Object.defineProperty(this, '__messageFields', { value: fields });
    }
    get data() { return this.__messageFields.data; }
    get origin() { return this.__messageFields.origin; }
    get lastEventId() { return this.__messageFields.lastEventId; }
    get source() { return this.__messageFields.source; }
    get ports() { return this.__messageFields.ports; }
    initMessageEvent(type, bubbles = undefined, cancelable, data, origin, lastEventId, source, ports) {
      this.initEvent(type, bubbles, cancelable);
      Object.assign(this.__messageFields, {
        data: data === undefined ? null : data,
        origin: origin === undefined ? '' : String(origin),
        lastEventId: lastEventId === undefined ? '' : String(lastEventId),
        source: source === undefined ? null : source,
        ports: Object.freeze(Array.from(ports || [])),
      });
    }
  }
  def(MessageEvent.prototype, Symbol.toStringTag, { value: 'MessageEvent', enumerable: false });
  global('MessageEvent', MessageEvent);

  // ------------------------------------------------------------ postMessage

  // postMessage(message, targetOrigin, transfer) and
  // postMessage(message, { targetOrigin, transfer }). Windows of a page share
  // one agent, so transferred MessagePorts are handed over as they are;
  // transferred ArrayBuffers are detached.
  function postMessageTo(win, message, options, transferArg) {
    let targetOrigin = '/';
    let transfer = transferArg;
    if (typeof options === 'string') targetOrigin = options;
    else if (options && typeof options === 'object') {
      if (options.targetOrigin !== undefined) targetOrigin = String(options.targetOrigin);
      if (options.transfer !== undefined) transfer = options.transfer;
    } else if (options !== undefined && options !== null) targetOrigin = String(options);
    // A window in another renderer process (out-of-process iframes): the
    // messaging prelude serializes it, ports included.
    if (N.isRemote(win)) {
      void G.MessageChannel;
      G.__rustomiumRemotePost(win, message, targetOrigin, transfer);
      return;
    }
    const ports = [];
    const buffers = [];
    if (transfer !== undefined && transfer !== null) {
      if (typeof transfer !== 'object' || typeof transfer[Symbol.iterator] !== 'function') {
        throw new TypeError("Failed to execute 'postMessage' on 'Window': The provided value cannot be converted to a sequence.");
      }
      for (const t of transfer) {
        // Ports of any realm of the page (an iframe's postMessage gets the
        // parent's ports).
        if (toStr.call(t) === '[object MessagePort]') {
          if (ports.includes(t)) throw fail('Message port is a duplicate of an earlier port.', 'DataCloneError');
          ports.push(t);
        } else if (toStr.call(t) === '[object ArrayBuffer]') {
          if (buffers.includes(t)) throw fail('ArrayBuffer is a duplicate of an earlier ArrayBuffer.', 'DataCloneError');
          buffers.push(t);
        } else {
          throw fail('Value does not have a transferable type.', 'DataCloneError');
        }
      }
    }
    const memory = new Map();
    ports.forEach((p, i) => memory.set(p, ['xport', i]));
    const record = serialize(message, memory);
    for (const b of buffers) { try { b.transfer(); } catch (e) { /* already detached */ } }
    N.post(win, ports.length ? { record, ports } : record, targetOrigin);
  }

  // Window is a [Global] interface: its operations live on the global.
  def(G, 'postMessage', {
    value: function postMessage(message, options = undefined, transfer) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'Window': 1 argument required");
      // (A bare `postMessage(…)` has no `this`.)
      postMessageTo(this ?? G, message, options, transfer);
    },
    writable: true,
  });

  N.registerRealmHook('receiveMessage', (payload, origin, source) => {
    let data;
    let ports = [];
    try {
      const memory = new Map();
      if (!Array.isArray(payload)) {
        ports = payload.ports;
        memory.set('ports', ports);
        payload = payload.record;
      }
      data = deserialize(payload, memory);
    } catch (e) {
      const err = new MessageEvent('messageerror', { origin, source: N.wrap(source) });
      N.trusted(err);
      N.dispatch(G, err);
      return;
    }
    const ev = new MessageEvent('message', { data, origin, source: N.wrap(source), ports });
    N.trusted(ev);
    N.dispatch(G, ev);
  });

  // ------------------------------------------------------------ cross-origin wrappers

  const blocked = (what) =>
    fail("Blocked a frame with origin \"" + N.origin() + "\" from accessing a cross-origin frame" + (what ? " ('" + String(what) + "')" : '') + '.', 'SecurityError');
  const wrappers = new WeakMap();
  const SAFE_SYMBOLS = [Symbol.toStringTag, Symbol.hasInstance, Symbol.isConcatSpreadable, 'then'];

  // The window itself once it became accessible (`document.domain`): a
  // wrapper handed out earlier then forwards to it.
  function accessible(win) {
    return N.accessible(win);
  }
  // `obj[k]` for a wrapper forwarding to `obj`: methods are bound to it
  // (calls through the wrapper have the wrapper as `this`), one bound
  // function per method so that identity holds.
  const boundMethods = new WeakMap();
  function forward(obj, k) {
    const v = Reflect.get(obj, k);
    if (typeof v !== 'function') return v;
    let m = boundMethods.get(obj);
    if (!m) boundMethods.set(obj, m = new Map());
    let b = m.get(v);
    if (!b) m.set(v, b = v.bind(obj));
    return b;
  }

  // The window of the browsing context of `win`, also once the context has
  // navigated to a document with another one (a WindowProxy).
  function follow(win) {
    const frame = N.frameOf(win);
    return () => {
      if (frame !== undefined) win = N.windowOf(frame, win);
      return win;
    };
  }

  function locationWrapper(at) {
    const target = Object.create(null);
    const methods = {
      replace: (url) => N.navigate(at(), String(url), true),
    };
    return new Proxy(target, {
      get(t, k) {
        const w = accessible(at());
        if (w) return forward(w.location, k);
        if (k === 'replace') return methods.replace;
        if (SAFE_SYMBOLS.includes(k)) return undefined;
        throw blocked(k);
      },
      set(t, k, v) {
        const w = accessible(at());
        if (w) return Reflect.set(w.location, k, v);
        if (k === 'href') {
          N.navigate(at(), String(v));
          return true;
        }
        throw blocked(k);
      },
      has(t, k) { throw blocked(k); },
      ownKeys() { return []; },
      getOwnPropertyDescriptor(t, k) { throw blocked(k); },
      defineProperty(t, k) { throw blocked(k); },
      deleteProperty(t, k) { throw blocked(k); },
      getPrototypeOf() { return null; },
      setPrototypeOf() { return false; },
      isExtensible() { return true; },
      preventExtensions() { throw blocked(); },
    });
  }

  function crossOriginWindow(win) {
    let p = wrappers.get(win);
    if (p) return p;
    const at = follow(win);
    const loc = locationWrapper(at);
    const fns = {
      postMessage: function postMessage(message, options = undefined, transfer) {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'Window': 1 argument required");
        postMessageTo(at(), message, options, transfer);
      },
      close() {},
      focus() {},
      blur() {},
    };
    const getters = {
      window: () => p,
      self: () => p,
      frames: () => p,
      length: () => N.count(at()),
      top: () => N.top(at()),
      parent: () => N.parent(at()),
      opener: () => null,
      closed: () => false,
      location: () => loc,
    };
    const target = Object.create(null);
    p = new Proxy(target, {
      get(t, k) {
        const w = accessible(at());
        if (w) return forward(w, k);
        if (typeof k === 'string') {
          if (Object.prototype.hasOwnProperty.call(getters, k)) return getters[k]();
          if (Object.prototype.hasOwnProperty.call(fns, k)) return fns[k];
          if (/^(0|[1-9][0-9]*)$/.test(k)) {
            const c = N.child(at(), Number(k));
            if (c !== undefined) return c;
          }
          // Child frames by name are visible across origins.
          const named = N.childNamed(at(), k);
          if (named !== undefined) return named;
        }
        if (SAFE_SYMBOLS.includes(k)) return undefined;
        throw blocked(k);
      },
      set(t, k, v) {
        const w = accessible(at());
        if (w) return Reflect.set(w, k, v);
        if (k === 'location') {
          N.navigate(at(), String(v));
          return true;
        }
        throw blocked(k);
      },
      has(t, k) {
        if (typeof k === 'string' && (k in getters || k in fns)) return true;
        if (typeof k === 'string' && N.childNamed(at(), k) !== undefined) return true;
        throw blocked(k);
      },
      ownKeys() { return Object.keys(getters).concat(Object.keys(fns)); },
      getOwnPropertyDescriptor(t, k) {
        if (typeof k === 'string' && k in getters) return { get: getters[k], set: undefined, enumerable: false, configurable: true };
        if (typeof k === 'string' && k in fns) return { value: fns[k], writable: false, enumerable: false, configurable: true };
        if (typeof k === 'string') {
          const named = N.childNamed(at(), k);
          if (named !== undefined) return { value: named, writable: false, enumerable: false, configurable: true };
        }
        throw blocked(k);
      },
      defineProperty(t, k) { throw blocked(k); },
      deleteProperty(t, k) { throw blocked(k); },
      getPrototypeOf() { return null; },
      setPrototypeOf() { return false; },
      isExtensible() { return true; },
      preventExtensions() { throw blocked(); },
    });
    wrappers.set(win, p);
    return p;
  }
  N.registerRealmHook('crossOriginWindow', crossOriginWindow);
  N.registerRealmHook('existingWrapper', (win) => wrappers.get(win));

  // Agent clusters are site-keyed (`Origin-Agent-Cluster` is not read; see
  // frames.rs `same_origin_domain`).
  // https://html.spec.whatwg.org/multipage/browsers.html#dom-originagentcluster
  if (!Object.prototype.hasOwnProperty.call(G, 'originAgentCluster')) {
    Object.defineProperty(G, 'originAgentCluster', {
      get: function originAgentCluster() { return false; },
      enumerable: true,
      configurable: true,
    });
  }
})
