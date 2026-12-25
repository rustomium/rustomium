// Workers and cross-thread messaging (see workers/mod.rs): the structured
// serialization algorithm with transfer lists, `MessagePort`,
// `MessageChannel`, `BroadcastChannel`, `Worker`, `SharedWorker`, the
// worker global scopes (`DedicatedWorkerGlobalScope`,
// `SharedWorkerGlobalScope`, `ServiceWorkerGlobalScope`), and service
// workers (`navigator.serviceWorker`, registrations, `clients`, lifecycle and
// fetch events). Runs once per realm after the other preludes; the natives
// `N` reach the agent's inbox and the cluster's port and channel tables.
//
// Specs: https://html.spec.whatwg.org/multipage/workers.html
//        https://html.spec.whatwg.org/multipage/web-messaging.html
//        https://html.spec.whatwg.org/multipage/structured-data.html
//        https://w3c.github.io/ServiceWorker/
(function (N) {
  'use strict';
  const G = globalThis;
  const { def } = N.shared;
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (msg, name) => new DOMException(msg, name);
  const KEY = {};
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const brand = (map, o, what) => {
    const s = map.get(o);
    if (!s) throw new TypeError(`Illegal invocation${what ? ` (${what})` : ''}`);
    return s;
  };
  const MessageEvent = G.MessageEvent;
  const trustedEvent = (ev) => { N.trusted(ev); return ev; };
  const fire = (target, ev) => N.dispatch(target, trustedEvent(ev));
  const AGENT = N.kind();

  // ------------------------------------------------------------ event handler attributes

  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  // `onmessage` on a port also starts it (enables its message queue).
  function handler(P, name, opts) {
    const slot = new WeakMap();
    getter(P, 'on' + name, function () {
      const h = slot.get(this);
      return h ? h.fn : null;
    }, function (v) {
      const old = slot.get(this);
      if (old) this.removeEventListener(name, old.listener);
      if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
        const fn = v;
        let listener;
        if (opts && opts.error) {
          // OnErrorEventHandler: (message, source, lineno, colno, error);
          // returning true cancels the event.
          listener = function (e) {
            if (typeof fn !== 'function') return;
            const r = e instanceof G.ErrorEvent
              ? fn.call(this, e.message, e.filename, e.lineno, e.colno, e.error)
              : fn.call(this, e);
            if (r === true) e.preventDefault();
          };
        } else {
          listener = function (e) {
            if (typeof fn !== 'function') return;
            const r = fn.call(this, e);
            if (r === false) e.preventDefault();
          };
        }
        slot.set(this, { fn, listener });
        this.addEventListener(name, listener);
        if (opts && opts.start) opts.start(this);
      } else {
        slot.delete(this);
      }
    });
  }

  // ------------------------------------------------------------ structured serialization

  const toStr = Object.prototype.toString;
  const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
  const taProto = Object.getPrototypeOf(Uint8Array.prototype);
  const taTag = Object.getOwnPropertyDescriptor(taProto, Symbol.toStringTag).get;
  const abDetached = (Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached') || {}).get;
  const abTransfer = ArrayBuffer.prototype.transfer;
  const abSlice = ArrayBuffer.prototype.slice;
  const TYPED = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array',
    'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array', 'Float16Array'];
  const ERRORS = ['Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError', 'URIError'];
  const isArrayBuffer = (v) => {
    try { return toStr.call(v) === '[object ArrayBuffer]' && typeof abSlice.call(v, 0, 0) === 'object'; } catch (e) { return false; }
  };
  const isDetached = (b) => !!(abDetached && abDetached.call(b));
  // A lazily loaded global (an accessor still) has no instances yet: do not
  // load it to find out (a descriptor lookup would).
  const loadedGlobal = (name) => N.loadedGlobal(name);
  const isBlob = (v) => { const B = loadedGlobal('Blob'); return typeof B === 'function' && v instanceof B; };
  const isFile = (v) => { const F = loadedGlobal('File'); return typeof F === 'function' && v instanceof F; };
  const blobBuffer = (b) => {
    const body = G.__rustomiumFormDataBody;
    if (typeof body === 'function') {
      const r = body(b);
      if (r && r[1] instanceof ArrayBuffer) return r[1];
    }
    throw fail('Blob object could not be cloned.', 'DataCloneError');
  };

  // CryptoKey (crypto.js's clone hook): its slots sealed in an opaque
  // object, and the key rebuilt from them.
  const cryptoSeal = (v) => (G.__rustomiumCryptoClone ? G.__rustomiumCryptoClone.serialize(v) : undefined);
  const cryptoUnseal = (sealed) => {
    if (!G.__rustomiumCryptoClone) throw fail('CryptoKey could not be cloned.', 'DataCloneError');
    return G.__rustomiumCryptoClone.deserialize(sealed);
  };

  // The canvas prelude's clone hook (canvas.js), once it is loaded (no
  // canvas objects exist before).
  const canvasHook = () => (loadedGlobal('ImageData') ? G.__rustomiumCanvasClone : undefined);
  // The hook, loading the canvas prelude (to rebuild canvas objects).
  const canvasLoad = () => { void G.ImageData; return G.__rustomiumCanvasClone; };

  // Validates a transfer list; returns { ports, buffers, others } (others:
  // transferable canvas objects).
  function transferList(transfer, source) {
    const ports = [];
    const buffers = [];
    const others = [];
    if (transfer === undefined || transfer === null) return { ports, buffers, others };
    if (typeof transfer !== 'object' || typeof transfer[Symbol.iterator] !== 'function') {
      throw new TypeError("Failed to execute 'postMessage': The provided value cannot be converted to a sequence.");
    }
    let i = 0;
    for (const t of transfer) {
      if (t instanceof MessagePort && PORTS.has(t)) {
        if (ports.includes(t)) throw fail(`Message port at index ${i} is a duplicate of an earlier port.`, 'DataCloneError');
        if (PORTS.get(t).shipped) throw fail(`Message port at index ${i} has been transferred before.`, 'DataCloneError');
        if (t === source) throw fail('Port at index ' + i + ' contains the source port.', 'DataCloneError');
        ports.push(t);
      } else if (isArrayBuffer(t)) {
        if (buffers.includes(t)) throw fail(`ArrayBuffer at index ${i} is a duplicate of an earlier ArrayBuffer.`, 'DataCloneError');
        if (isDetached(t)) throw fail(`ArrayBuffer at index ${i} is already detached.`, 'DataCloneError');
        buffers.push(t);
      } else if (canvasHook() && canvasHook().transferable(t)) {
        if (others.includes(t)) throw fail(`Value at index ${i} is a duplicate of an earlier value.`, 'DataCloneError');
        canvasHook().checkTransfer(t);
        others.push(t);
      } else if (t === null || (typeof t !== 'object' && typeof t !== 'function')) {
        throw new TypeError(`Failed to execute 'postMessage': Value at index ${i} is not an object.`);
      } else {
        throw fail(`Value at index ${i} does not have a transferable type.`, 'DataCloneError');
      }
      i++;
    }
    return { ports, buffers, others };
  }

  // The stack an error or DOMException keeps (its `stack` accessor's;
  // else an own data property's), carried by clones.
  function stackOf(v) {
    const s = N.errorStack(v);
    if (s !== undefined) return s;
    const d = Object.getOwnPropertyDescriptor(v, 'stack');
    return d && typeof d.value === 'string' ? d.value : undefined;
  }

  // The structured serialization algorithm: returns a record (nested arrays,
  // see clone.rs) and the transferred ports. Transferred ArrayBuffers are
  // detached here.
  function serialize(value, transfer, source) {
    const { ports, buffers, others } = transferList(transfer, source);
    const memory = new Map();
    const abRecords = new Map();
    function ser(v) {
      const t = typeof v;
      if (v === null || t === 'undefined' || t === 'boolean' || t === 'number' || t === 'string') return ['p', v];
      if (t === 'bigint') return ['bi', v.toString()];
      if (t === 'symbol') throw fail('Symbol values cannot be cloned.', 'DataCloneError');
      if (memory.has(v)) return ['ref', memory.get(v)];
      if (t === 'function') throw fail('A function could not be cloned.', 'DataCloneError');
      if (v instanceof MessagePort && PORTS.has(v)) {
        const i = ports.indexOf(v);
        if (i < 0) throw fail('A MessagePort could not be cloned because it was not transferred.', 'DataCloneError');
        return ['port', i];
      }
      const id = memory.size;
      memory.set(v, id);
      if (ArrayBuffer.isView(v)) {
        const name = taTag.call(v);
        if (name && TYPED.includes(name)) return ['ta', id, name, ser(v.buffer), v.byteOffset, v.length];
        return ['dv', id, ser(v.buffer), v.byteOffset, v.byteLength];
      }
      const kind = toStr.call(v);
      switch (kind) {
        case '[object ArrayBuffer]': {
          if (isDetached(v)) throw fail('An ArrayBuffer is detached and could not be cloned.', 'DataCloneError');
          if (typeof G.SharedArrayBuffer === 'function' && v instanceof G.SharedArrayBuffer) {
            throw fail('SharedArrayBuffer cannot be cloned here.', 'DataCloneError');
          }
          const rec = ['ab', id, v];
          abRecords.set(v, rec);
          return rec;
        }
        case '[object Date]': return ['d', id, Date.prototype.getTime.call(v)];
        case '[object RegExp]': return ['r', id, v.source, v.flags];
        case '[object Boolean]': return ['B', id, Boolean.prototype.valueOf.call(v)];
        case '[object Number]': return ['N', id, Number.prototype.valueOf.call(v)];
        case '[object String]': return ['S', id, String.prototype.valueOf.call(v)];
        case '[object BigInt]': return ['Z', id, BigInt.prototype.valueOf.call(v).toString()];
        case '[object Map]': {
          const entries = [];
          Map.prototype.forEach.call(v, (val, k) => entries.push([k, val]));
          return ['m', id, entries.map(([k, val]) => [ser(k), ser(val)])];
        }
        case '[object Set]': {
          const items = [];
          Set.prototype.forEach.call(v, (val) => items.push(val));
          return ['s', id, items.map(ser)];
        }
        case '[object Error]': {
          let name = 'Error';
          try { const n = v.name; if (ERRORS.includes(n)) name = n; } catch (e) { /* keep Error */ }
          const md = Object.getOwnPropertyDescriptor(v, 'message');
          const message = md && 'value' in md ? String(md.value) : undefined;
          return ['e', id, name, message, stackOf(v)];
        }
        case '[object Array]': {
          const out = [];
          for (const k of Object.keys(v)) if (hasOwn(v, k)) out.push([k, ser(v[k])]);
          return ['a', id, v.length >>> 0, out];
        }
        default: break;
      }
      if (kind === '[object WebAssembly.Module]') {
        // Within the agent cluster: the receiver compiles the bytes again.
        const bytes = N.wasmModuleBytes(v);
        if (bytes !== undefined) return ['wasm', id, bytes];
      }
      if (N.isDOMException(v)) {
        return ['x', id, String(v.message), String(v.name), stackOf(v)];
      }
      const geo = N.shared.geometry.serialize(v);
      if (geo) return ['geo', id, geo[0], geo.slice(1)];
      const sealed = cryptoSeal(v);
      if (sealed) return ['cryptokey', id, sealed];
      // FileSystemHandle (fs.js's clone hook; none exists before it ran).
      const fsh = G.__rustomiumFsClone && G.__rustomiumFsClone.serialize(v);
      if (fsh) return ['fsh', id, fsh];
      const canvas = canvasHook();
      if (canvas) {
        const f = canvas.serialize(v, others.includes(v));
        if (f) return [f[0], id, ...f.slice(1)];
      }
      if (isBlob(v)) {
        if (isFile(v)) return ['file', id, String(v.name), String(v.type), Number(v.lastModified), blobBuffer(v)];
        return ['blob', id, String(v.type), blobBuffer(v)];
      }
      if (kind !== '[object Object]' || (typeof G.Node === 'function' && v instanceof G.Node) || v === G ||
        (typeof EventTarget === 'function' && v instanceof EventTarget) || (G.Window && v instanceof G.Window)) {
        throw fail(`${kind.slice(8, -1)} object could not be cloned.`, 'DataCloneError');
      }
      const out = [];
      for (const k of Object.keys(v)) {
        if (!hasOwn(v, k)) continue;
        out.push([k, ser(v[k])]);
      }
      return ['o', id, out];
    }
    const record = ser(value);
    for (const o of others) canvasHook().detach(o);
    // Transfer: detach the buffers in this realm; their contents travel.
    for (const b of buffers) {
      const moved = abTransfer.call(b);
      const rec = abRecords.get(b);
      if (rec) rec[2] = moved;
    }
    return { record, ports };
  }

  // Rebuilds a record in this realm; `ports` are the new MessagePort objects.
  function deserialize(record, ports) {
    const memory = [];
    function des(rec) {
      const kind = rec[0];
      switch (kind) {
        case 'p': return rec[1];
        case 'bi': return BigInt(rec[1]);
        case 'ref': return memory[rec[1]];
        case 'port': return ports[rec[1]];
        default: break;
      }
      const id = rec[1];
      let out;
      switch (kind) {
        case 'ab': out = rec[2]; break;
        case 'ta': {
          const Ctor = G[rec[2]] || Uint8Array;
          memory[id] = undefined;
          const buf = des(rec[3]);
          out = new Ctor(buf, rec[4], rec[5]);
          break;
        }
        case 'dv': { memory[id] = undefined; out = new DataView(des(rec[2]), rec[3], rec[4]); break; }
        case 'd': out = new Date(rec[2]); break;
        case 'r': out = new RegExp(rec[2], rec[3]); break;
        case 'B': out = Object(Boolean(rec[2])); break;
        case 'N': out = Object(Number(rec[2])); break;
        case 'S': out = Object(String(rec[2])); break;
        case 'Z': out = Object(BigInt(rec[2])); break;
        case 'e': {
          const C = { EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError }[rec[2]] || Error;
          out = rec[3] === undefined ? new C() : new C(rec[3]);
          N.setErrorStack(out, rec[4]);
          break;
        }
        case 'x': out = new DOMException(rec[2], rec[3]); N.setErrorStack(out, rec[4]); break;
        case 'wasm':
          if (typeof G.WebAssembly !== 'object') throw fail('WebAssembly.Module could not be cloned.', 'DataCloneError');
          out = N.wasmModule(rec[2]);
          break;
        case 'geo': out = N.shared.geometry.deserialize(rec[2], rec[3]); break;
        case 'cryptokey': out = cryptoUnseal(rec[2]); break;
        case 'fsh':
          void G.FileSystemHandle; // Loads fs.js.
          if (!G.__rustomiumFsClone) throw fail('FileSystemHandle could not be cloned.', 'DataCloneError');
          out = G.__rustomiumFsClone.deserialize(rec[2]);
          break;
        case 'imgdata': case 'imgbmp': case 'offscreen':
          out = canvasLoad().deserialize(kind, rec.slice(2));
          break;
        case 'blob':
          out = typeof G.Blob === 'function' ? new G.Blob([rec[3]], { type: rec[2] }) : rec[3];
          break;
        case 'file':
          out = typeof G.File === 'function' ? new G.File([rec[5]], rec[2], { type: rec[3], lastModified: rec[4] }) : rec[5];
          break;
        case 'm':
          out = new Map();
          memory[id] = out;
          for (const [k, v] of rec[2]) out.set(des(k), des(v));
          return out;
        case 's':
          out = new Set();
          memory[id] = out;
          for (const v of rec[2]) out.add(des(v));
          return out;
        case 'a':
          out = new Array(rec[2]);
          memory[id] = out;
          for (const [k, v] of rec[3]) out[k] = des(v);
          return out;
        case 'o':
          out = {};
          memory[id] = out;
          for (const [k, v] of rec[2]) out[k] = des(v);
          return out;
        default:
          throw fail('Invalid serialized data.', 'DataCloneError');
      }
      memory[id] = out;
      return out;
    }
    return des(record);
  }

  // postMessage(message, transfer) / postMessage(message, { transfer }).
  function transferArg(options) {
    if (options === undefined || options === null) return undefined;
    if (typeof options === 'object' && typeof options[Symbol.iterator] === 'function') return options;
    if (typeof options === 'object' || typeof options === 'function') {
      const t = options.transfer;
      return t === undefined ? undefined : t;
    }
    throw new TypeError("Failed to execute 'postMessage': The provided value is not of type 'StructuredSerializeOptions'.");
  }

  // ------------------------------------------------------------ MessagePort, MessageChannel

  const PORTS = new WeakMap();
  const portsById = new Map();
  class MessagePort extends EventTarget {
    constructor(token, id) {
      if (token !== KEY) illegal();
      super();
      PORTS.set(this, { id, started: false, closed: false, shipped: false });
      portsById.set(id, this);
    }
    postMessage(message, options) {
      const s = brand(PORTS, this, 'MessagePort');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'MessagePort': 1 argument required, but only 0 present.");
      const { record, ports } = serialize(message, transferArg(options), this);
      const ids = ports.map((p) => PORTS.get(p).id);
      if (s.closed || s.shipped) {
        // Not entangled: the message is dropped, the ports still move.
        for (const p of ports) shipLocal(p);
        return;
      }
      N.portPost(s.id, record, ids);
      for (const p of ports) shipLocal(p);
    }
    start() {
      const s = brand(PORTS, this, 'MessagePort');
      if (s.closed || s.shipped || s.started) return;
      s.started = true;
      N.portStart(s.id);
    }
    close() {
      const s = brand(PORTS, this, 'MessagePort');
      if (s.closed) return;
      s.closed = true;
      if (!s.shipped) {
        portsById.delete(s.id);
        N.portClose(s.id);
      }
    }
  }
  tag(MessagePort, 'MessagePort');
  const startPort = (p) => p.start();
  handler(MessagePort.prototype, 'message', { start: startPort });
  handler(MessagePort.prototype, 'messageerror');
  handler(MessagePort.prototype, 'close');
  for (const k of ['postMessage', 'start', 'close']) {
    Object.defineProperty(MessagePort.prototype, k, Object.assign(Object.getOwnPropertyDescriptor(MessagePort.prototype, k), { enumerable: true }));
  }

  // The port moved to another agent: this object is neutered.
  function shipLocal(p) {
    const s = PORTS.get(p);
    s.shipped = true;
    portsById.delete(s.id);
  }
  // A port handed to this realm (claimed by the natives).
  function portFor(id) {
    return portsById.get(id) || new MessagePort(KEY, id);
  }

  class MessageChannel {
    constructor() {
      if (!new.target) throw new TypeError("Failed to construct 'MessageChannel': Please use the 'new' operator.");
      const [a, b] = N.channel();
      Object.defineProperty(this, '__ports', { value: [new MessagePort(KEY, a), new MessagePort(KEY, b)] });
    }
    get port1() { return this.__ports[0]; }
    get port2() { return this.__ports[1]; }
  }
  tag(MessageChannel, 'MessageChannel');
  global('MessagePort', MessagePort);
  global('MessageChannel', MessageChannel);

  // structuredClone(value, { transfer }) (HTML §2.7.10): with a transfer
  // list the value goes through this module's serializer, so transferred
  // ports and ArrayBuffers move to the clone (the originals are detached).
  const baseClone = G.structuredClone;
  if (typeof baseClone === 'function') {
    global('structuredClone', function structuredClone(value, options) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'structuredClone': 1 argument required, but only 0 present.");
      let transfer;
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object' && typeof options !== 'function') {
          throw new TypeError("Failed to execute 'structuredClone': The provided value is not of type 'StructuredSerializeOptions'.");
        }
        transfer = options.transfer;
      }
      if (transfer === undefined) return baseClone(value);
      const { record, ports } = serialize(value, transfer, null);
      const fresh = ports.map((p) => {
        const id = PORTS.get(p).id;
        shipLocal(p);
        return new MessagePort(KEY, id);
      });
      return deserialize(N.cloneRecord(record), fresh);
    });
  }

  // Serialization for the other preludes (webaudio.js, audioworklet.js:
  // AudioWorkletNodeOptions and the processors' ports).
  Object.defineProperty(G, '__rustomiumClone', {
    value: Object.freeze({
      serialize(value, transfer) {
        const { record, ports } = serialize(value, transfer, null);
        const ids = ports.map((p) => PORTS.get(p).id);
        for (const p of ports) shipLocal(p);
        return [record, ids];
      },
      deserialize(record, ids) { return deserialize(record, Array.from(ids || [], portFor)); },
      port(id) { return portFor(id); },
    }),
    configurable: true,
  });

  // ------------------------------------------------------------ BroadcastChannel

  // https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts
  const CHANNELS = new WeakMap();
  const channelsById = new Map();
  class BroadcastChannel extends EventTarget {
    constructor(name) {
      if (!new.target) throw new TypeError("Failed to construct 'BroadcastChannel': Please use the 'new' operator.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'BroadcastChannel': 1 argument required, but only 0 present.");
      super();
      const n = String(name);
      const id = N.bcOpen(n);
      CHANNELS.set(this, { id, name: n, closed: false });
      channelsById.set(id, this);
    }
    get name() { return brand(CHANNELS, this, 'BroadcastChannel').name; }
    postMessage(message) {
      const s = brand(CHANNELS, this, 'BroadcastChannel');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'BroadcastChannel': 1 argument required, but only 0 present.");
      if (s.closed) throw fail("Failed to execute 'postMessage' on 'BroadcastChannel': Channel is closed", 'InvalidStateError');
      const { record } = serialize(message, undefined, null);
      N.bcPost(s.id, record);
    }
    close() {
      const s = brand(CHANNELS, this, 'BroadcastChannel');
      if (s.closed) return;
      s.closed = true;
      channelsById.delete(s.id);
      N.bcClose(s.id);
    }
  }
  tag(BroadcastChannel, 'BroadcastChannel');
  handler(BroadcastChannel.prototype, 'message');
  handler(BroadcastChannel.prototype, 'messageerror');
  global('BroadcastChannel', BroadcastChannel);

  // ------------------------------------------------------------ Worker, SharedWorker

  let workerUrl = '';
  const baseURL = () => {
    if (workerUrl) return workerUrl;
    try { return G.document.baseURI; } catch (e) { return undefined; }
  };
  function scriptURL(url, what) {
    // Conversion errors propagate as they are (not as a SyntaxError).
    const text = N.trustedString(url, 'TrustedScriptURL', `${what} constructor`);
    let u;
    try {
      u = new URL(text, baseURL());
    } catch (e) {
      throw fail(`Failed to construct '${what}': The URL '${text}' is invalid.`, 'SyntaxError');
    }
    // Same origin only, or data: URLs (an opaque origin, or the creator's
    // for object URLs, which are data: URLs in this engine).
    if (u.protocol !== 'data:' && u.origin !== N.origin()) {
      throw fail(`Failed to construct '${what}': Script at '${u.href}' cannot be accessed from origin '${N.origin()}'.`, 'SecurityError');
    }
    return u.href;
  }
  const enumArg = (v, values, dflt, what) => {
    if (v === undefined) return dflt;
    const s = String(v);
    if (!values.includes(s)) throw new TypeError(`Failed to construct '${what}': The provided value '${s}' is not a valid enum value.`);
    return s;
  };

  const WORKERS = new WeakMap();
  const workersById = new Map();
  class Worker extends EventTarget {
    constructor(url, options) {
      if (!new.target) throw new TypeError("Failed to construct 'Worker': Please use the 'new' operator.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'Worker': 1 argument required, but only 0 present.");
      const href = scriptURL(url, 'Worker');
      options = options === undefined || options === null ? {} : options;
      const type = enumArg(options.type, ['classic', 'module'], 'classic', 'Worker');
      const credentials = enumArg(options.credentials, ['omit', 'same-origin', 'include'], 'same-origin', 'Worker');
      const name = options.name === undefined ? '' : String(options.name);
      super();
      const id = N.spawn(href, type, name, credentials);
      WORKERS.set(this, { id, terminated: false });
      workersById.set(id, this);
    }
    postMessage(message, options) {
      const s = brand(WORKERS, this, 'Worker');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'Worker': 1 argument required, but only 0 present.");
      const { record, ports } = serialize(message, transferArg(options), null);
      if (s.terminated) { for (const p of ports) shipLocal(p); return; }
      N.workerPost(s.id, record, ports.map((p) => PORTS.get(p).id));
      for (const p of ports) shipLocal(p);
    }
    terminate() {
      const s = brand(WORKERS, this, 'Worker');
      if (s.terminated) return;
      s.terminated = true;
      workersById.delete(s.id);
      N.terminate(s.id);
    }
  }
  tag(Worker, 'Worker');
  handler(Worker.prototype, 'message');
  handler(Worker.prototype, 'messageerror');
  handler(Worker.prototype, 'error');
  for (const k of ['postMessage', 'terminate']) {
    Object.defineProperty(Worker.prototype, k, Object.assign(Object.getOwnPropertyDescriptor(Worker.prototype, k), { enumerable: true }));
  }

  const SHARED = new WeakMap();
  const sharedByPort = new Map();
  class SharedWorker extends EventTarget {
    constructor(url, options) {
      if (!new.target) throw new TypeError("Failed to construct 'SharedWorker': Please use the 'new' operator.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'SharedWorker': 1 argument required, but only 0 present.");
      const href = scriptURL(url, 'SharedWorker');
      let name = '';
      let type = 'classic';
      let credentials = 'same-origin';
      if (typeof options === 'string') name = options;
      else if (options !== undefined && options !== null && typeof options === 'object') {
        if (options.name !== undefined) name = String(options.name);
        type = enumArg(options.type, ['classic', 'module'], 'classic', 'SharedWorker');
        credentials = enumArg(options.credentials, ['omit', 'same-origin', 'include'], 'same-origin', 'SharedWorker');
      } else if (options !== undefined) name = String(options);
      super();
      if (!N.workerAllowed(href)) {
        SHARED.set(this, { port: new G.MessageChannel().port1 });
        queueMicrotask(() => fire(this, new Event('error')));
        return;
      }
      const id = N.connectShared(href, name, type, credentials);
      SHARED.set(this, { port: new MessagePort(KEY, id) });
      sharedByPort.set(id, this);
    }
    get port() { return brand(SHARED, this, 'SharedWorker').port; }
  }
  tag(SharedWorker, 'SharedWorker');
  handler(SharedWorker.prototype, 'error');

  global('Worker', Worker);
  if (AGENT === 'window' || AGENT === 'dedicated') {
    if (AGENT === 'window') global('SharedWorker', SharedWorker);
  }

  // ------------------------------------------------------------ delivery

  function messageEvent(type, init) {
    return trustedEvent(new MessageEvent(type, init));
  }
  function deliverMessage(target, record, portIds, extra) {
    const ports = Array.from(portIds || [], portFor);
    let data;
    try {
      data = deserialize(record, ports);
    } catch (e) {
      N.dispatch(target, messageEvent('messageerror', Object.assign({ data: null, ports: [] }, extra)));
      return;
    }
    const ev = messageEvent('message', Object.assign({ data, ports }, extra));
    // The UA sets `data` as is (an init dictionary would turn undefined
    // into null).
    if (data === undefined && ev.__messageFields) ev.__messageFields.data = undefined;
    N.dispatch(target, ev);
  }

  N.setDeliver(function agentDeliver(kind, id, a, b, c, d) {
    switch (kind) {
      case 'worker-message': {
        const w = workersById.get(id);
        if (w) deliverMessage(w, a, b, { origin: '' });
        return;
      }
      case 'worker-messageerror': {
        const w = workersById.get(id);
        if (w) N.dispatch(w, messageEvent('messageerror', { data: null }));
        return;
      }
      case 'worker-error': {
        const w = workersById.get(id);
        if (!w) return;
        const ev = trustedEvent(new G.ErrorEvent('error', { message: a, filename: b, lineno: c, colno: d, cancelable: true }));
        const notCanceled = N.dispatch(w, ev);
        if (notCanceled) {
          if (AGENT === 'dedicated') throw ev.error !== undefined && ev.error !== null ? ev.error : new Error(String(a).replace(/^Uncaught /, ''));
          console.error(`${a} (${b}:${c})`);
        }
        return;
      }
      case 'worker-loadfailed': {
        const w = workersById.get(id);
        if (w) N.dispatch(w, trustedEvent(new Event('error', { cancelable: false })));
        return;
      }
      case 'shared-loadfailed': {
        const w = sharedByPort.get(id);
        sharedByPort.delete(id);
        if (w) N.dispatch(w, trustedEvent(new Event('error', { cancelable: false })));
        return;
      }
      case 'global-message':
        if (!closing) deliverMessage(G, a, b, { origin: '' });
        return;
      case 'remote-message':
        // A window message from another renderer process (out-of-process
        // iframes): `c` is the sender's origin, `d` its WindowProxy.
        deliverMessage(G, a, b, { origin: c, source: d });
        return;
      case 'port-message': {
        const p = portsById.get(id);
        if (p && !PORTS.get(p).closed) deliverMessage(p, a, b, { origin: '' });
        return;
      }
      case 'broadcast': {
        const ch = channelsById.get(id);
        if (!ch || CHANNELS.get(ch).closed) return;
        deliverMessage(ch, a, [], { origin: b });
        return;
      }
      case 'connect': {
        const port = portFor(id);
        N.dispatch(G, messageEvent('connect', { data: '', origin: '', ports: [port], source: port }));
        return;
      }
      default:
        if (typeof serviceDeliver === 'function') serviceDeliver(kind, id, a, b, c, d);
    }
  });

  // postMessage to a window in another renderer process (frames.js calls
  // this for remote WindowProxies): serialized here so that transferred
  // MessagePorts move with the message.
  if (AGENT === 'window') {
    Object.defineProperty(G, '__rustomiumRemotePost', {
      value: function remotePost(win, message, targetOrigin, transfer) {
        const { record, ports } = serialize(message, transfer);
        const ids = ports.map((p) => PORTS.get(p).id);
        N.remotePost(win, record, ids, targetOrigin);
        for (const p of ports) shipLocal(p);
      },
      configurable: true,
    });
  }

  // ------------------------------------------------------------ worklet global scopes

  // https://html.spec.whatwg.org/multipage/worklets.html#worklet-global-scopes:
  // no `self`, timers or networking; the interfaces exposed to
  // AudioWorklet (Web Audio §1.33) and the ECMAScript globals. The audio
  // prelude (audioworklet.js) adds AudioWorkletGlobalScope's members.
  const WORKLET_NAMES = new Set(['console', 'EventTarget', 'Event', 'MessageEvent', 'MessagePort',
    'DOMException', 'TextEncoder', 'TextDecoder', 'WebAssembly', 'Iterator']);
  function workletScope() {
    const es = new Set(N.esGlobals());
    const allowed = (name) => es.has(name) || WORKLET_NAMES.has(name) || /^__rustomium/.test(name);
    for (const k of WORKLET_NAMES) { try { void G[k]; } catch (e) { /* lazy global */ } }
    const chain = [];
    for (let p = Object.getPrototypeOf(G); p && p !== Object.prototype; p = Object.getPrototypeOf(p)) chain.push(p);
    for (const p of chain) {
      for (const k of Object.getOwnPropertyNames(p)) {
        if (k === 'constructor' || !allowed(k) || hasOwn(G, k)) continue;
        try { Object.defineProperty(G, k, Object.getOwnPropertyDescriptor(p, k)); } catch (e) { /* keep going */ }
      }
    }
    for (const k of Object.getOwnPropertyNames(G)) {
      if (!allowed(k)) {
        try { delete G[k]; } catch (e) { /* non-configurable */ }
      }
    }
    const WorkletGlobalScope = function WorkletGlobalScope() { illegal(); };
    Object.defineProperty(WorkletGlobalScope.prototype, Symbol.toStringTag, { value: 'WorkletGlobalScope', configurable: true });
    const AudioWorkletGlobalScope = function AudioWorkletGlobalScope() { illegal(); };
    AudioWorkletGlobalScope.prototype = Object.create(WorkletGlobalScope.prototype, {
      constructor: { value: AudioWorkletGlobalScope, writable: true, configurable: true },
    });
    Object.setPrototypeOf(AudioWorkletGlobalScope, WorkletGlobalScope);
    Object.defineProperty(AudioWorkletGlobalScope.prototype, Symbol.toStringTag, { value: 'AudioWorkletGlobalScope', configurable: true });
    Object.setPrototypeOf(G, AudioWorkletGlobalScope.prototype);
    global('WorkletGlobalScope', WorkletGlobalScope);
    global('AudioWorkletGlobalScope', AudioWorkletGlobalScope);
  }

  // ------------------------------------------------------------ worker global scopes

  let closing = false;

  // Web APIs exposed in workers (besides the ECMAScript globals).
  const WORKER_NAMES = new Set(['self', 'location', 'navigator', 'console', 'setTimeout', 'clearTimeout',
    'setInterval', 'clearInterval', 'queueMicrotask', 'structuredClone', 'atob', 'btoa', 'reportError', 'fetch',
    'crypto', 'performance', 'indexedDB', 'caches', 'origin', 'isSecureContext', 'crossOriginIsolated',
    'EventTarget', 'Event', 'CustomEvent', 'ErrorEvent', 'MessageEvent', 'PromiseRejectionEvent', 'ProgressEvent',
    'CloseEvent', 'DOMException', 'AbortController', 'AbortSignal', 'URL', 'URLSearchParams', 'URLPattern',
    'TextEncoder', 'TextDecoder', 'TextEncoderStream', 'TextDecoderStream', 'Blob', 'File', 'FileReader',
    'FileReaderSync', 'FileList', 'FormData', 'Headers', 'Request', 'Response', 'XMLHttpRequest',
    'XMLHttpRequestEventTarget', 'XMLHttpRequestUpload', 'MessageChannel', 'MessagePort', 'BroadcastChannel',
    'Worker', 'EventSource', 'ReportingObserver', 'WebSocket', 'ImageData', 'ImageBitmap', 'createImageBitmap', 'OffscreenCanvas',
    'OffscreenCanvasRenderingContext2D', 'Path2D', 'CanvasGradient', 'CanvasPattern', 'TextMetrics',
    'DOMMatrix', 'DOMMatrixReadOnly', 'DOMPoint', 'DOMPointReadOnly', 'DOMRect', 'DOMRectReadOnly', 'DOMQuad',
    'DOMStringList', 'Crypto', 'CryptoKey', 'SubtleCrypto', 'Performance', 'PerformanceEntry', 'PerformanceMark',
    'PerformanceMeasure', 'PerformanceObserver', 'PerformanceObserverEntryList', 'PerformanceResourceTiming',
    'PerformanceServerTiming',
    'StorageManager', 'Cache', 'CacheStorage', 'Notification', 'FontFace', 'FontFaceSet', 'FontFaceSetLoadEvent',
    'Lock', 'LockManager', 'CompressionStream', 'DecompressionStream', 'ByteLengthQueuingStrategy',
    'CountQueuingStrategy', 'WebAssembly', 'GPU', 'NavigatorUAData', 'TrustedTypePolicyFactory', 'trustedTypes',
    'TrustedHTML', 'TrustedScript', 'TrustedScriptURL', 'TrustedTypePolicy', 'Iterator', 'scheduler', 'Scheduler',
    'TaskController', 'TaskSignal', 'TaskPriorityChangeEvent']);
  const WORKER_FAMILIES = /^(IDB|Readable|Writable|Transform|FileSystem|__rustomium)/;
  // WebCodecs: [Exposed=(Window,DedicatedWorker)].
  const DEDICATED_NAMES = new Set(['VideoColorSpace', 'EncodedVideoChunk', 'EncodedAudioChunk', 'AudioData',
    'VideoFrame', 'VideoDecoder', 'AudioDecoder', 'VideoEncoder', 'AudioEncoder', 'ImageDecoder', 'ImageTrack',
    'ImageTrackList']);

  N.setHook('workerScope', function workerScope(kind) {
    if (kind === 'audioworklet') { workletScope(); return; }
    const info = N.info();
    workerUrl = info[0];
    const workerName = info[1];
    const isModule = info[2];
    const scope = info[3];
    const es = new Set(N.esGlobals());
    const dedicated = kind !== 'shared' && kind !== 'service';
    const allowed = (name) => es.has(name) || WORKER_NAMES.has(name) || WORKER_FAMILIES.test(name) ||
      (dedicated && DEDICATED_NAMES.has(name));

    // Capture what the worker keeps from the window environment.
    let fontSet = null;
    // (Its set waits for no document: see fonts.js.)
    N.shared.worker = true;
    try { fontSet = G.document ? G.document.fonts : null; } catch (e) { /* no fonts */ }
    const nav = G.navigator || {};
    const navValues = {};
    for (const k of ['userAgent', 'appCodeName', 'appName', 'appVersion', 'platform', 'product', 'language',
      'languages', 'onLine', 'hardwareConcurrency', 'deviceMemory', 'locks', 'connection', 'gpu']) {
      try { navValues[k] = nav[k]; } catch (e) { /* missing */ }
    }
    // `navigator.storage` comes with the storage prelude, which a worker
    // loads on first use: read it when asked. `userAgentData` depends on
    // the context being secure, which is not known yet here.
    const lazyNav = ['storage', 'userAgentData'].filter((k) => k in nav);

    // Interfaces.
    const EventTargetProto = EventTarget.prototype;
    function makeInterface(name, parentProto) {
      const C = function () { illegal(); };
      Object.defineProperty(C, 'name', { value: name });
      const proto = Object.create(parentProto);
      Object.defineProperty(proto, 'constructor', { value: C, writable: true, configurable: true });
      Object.defineProperty(C, 'prototype', { value: proto, writable: false });
      Object.defineProperty(proto, Symbol.toStringTag, { value: name, configurable: true });
      if (parentProto !== EventTargetProto && parentProto.constructor) Object.setPrototypeOf(C, parentProto.constructor);
      else Object.setPrototypeOf(C, EventTarget);
      return C;
    }
    const WorkerGlobalScope = makeInterface('WorkerGlobalScope', EventTargetProto);
    const scopeName = kind === 'shared' ? 'SharedWorkerGlobalScope'
      : kind === 'service' ? 'ServiceWorkerGlobalScope' : 'DedicatedWorkerGlobalScope';
    const Scope = makeInterface(scopeName, WorkerGlobalScope.prototype);

    // Copy allowed members that live on Window.prototype (or the named
    // properties object) onto the global, then drop everything else.
    const chain = [];
    for (let p = Object.getPrototypeOf(G); p && p !== EventTargetProto && p !== Object.prototype; p = Object.getPrototypeOf(p)) chain.push(p);
    for (const p of chain) {
      for (const k of Object.getOwnPropertyNames(p)) {
        if (k === 'constructor' || !allowed(k) || hasOwn(G, k)) continue;
        try { Object.defineProperty(G, k, Object.getOwnPropertyDescriptor(p, k)); } catch (e) { /* keep going */ }
      }
    }
    for (const k of Object.getOwnPropertyNames(G)) {
      if (!allowed(k)) {
        try { delete G[k]; } catch (e) { /* non-configurable */ }
      }
    }
    for (const k of ['self', 'location', 'navigator', 'origin']) {
      try { delete G[k]; } catch (e) { /* non-configurable */ }
    }
    Object.setPrototypeOf(G, Scope.prototype);

    // WorkerLocation (https://html.spec.whatwg.org/multipage/workers.html#worker-locations)
    const LOC = new WeakMap();
    // (A redirect of the script moves the worker after this ran.)
    const locationOf = (o) => {
      brand(LOC, o);
      const href = N.workerUrl();
      let parsed = LOC.get(o);
      if (parsed.href !== href) {
        parsed = { href, url: new URL(href) };
        LOC.set(o, parsed);
      }
      return parsed.url;
    };
    class WorkerLocation {
      constructor(token) { if (token !== KEY) illegal(); LOC.set(this, {}); }
      get href() { return locationOf(this).href; }
      get origin() { return locationOf(this).origin; }
      get protocol() { return locationOf(this).protocol; }
      get host() { return locationOf(this).host; }
      get hostname() { return locationOf(this).hostname; }
      get port() { return locationOf(this).port; }
      get pathname() { return locationOf(this).pathname; }
      get search() { return locationOf(this).search; }
      get hash() { return locationOf(this).hash; }
      toString() { return locationOf(this).href; }
    }
    tag(WorkerLocation, 'WorkerLocation');
    for (const k of ['href', 'origin', 'protocol', 'host', 'hostname', 'port', 'pathname', 'search', 'hash', 'toString']) {
      Object.defineProperty(WorkerLocation.prototype, k, Object.assign(Object.getOwnPropertyDescriptor(WorkerLocation.prototype, k), { enumerable: true }));
    }
    const location = new WorkerLocation(KEY);

    // WorkerNavigator (https://html.spec.whatwg.org/multipage/workers.html#workernavigator)
    class WorkerNavigator { constructor(token) { if (token !== KEY) illegal(); } }
    tag(WorkerNavigator, 'WorkerNavigator');
    for (const k of Object.keys(navValues)) {
      if (navValues[k] === undefined) continue;
      getter(WorkerNavigator.prototype, k, function () {
        const v = navValues[k];
        return Array.isArray(v) ? v.slice() : v;
      });
    }
    for (const k of lazyNav) getter(WorkerNavigator.prototype, k, function () { return nav[k]; });
    const navigator = new WorkerNavigator(KEY);

    const P = WorkerGlobalScope.prototype;
    const SP = Scope.prototype;
    const unforgeableSelf = { get() { return G; }, set(v) { Object.defineProperty(G, 'self', { value: v, writable: true, configurable: true, enumerable: true }); } };
    def(G, 'self', unforgeableSelf);
    def(G, 'location', { get() { return location; } });
    def(G, 'navigator', { get() { return navigator; } });
    // FontFaceSetSource (https://drafts.csswg.org/css-font-loading/#fontfacesetsource)
    if (fontSet) def(P, 'fonts', { get() { return fontSet; } });
    let originValue = N.origin();
    def(G, 'origin', { get() { return originValue; }, set(v) { originValue = v; } });
    method(P, 'importScripts', function importScripts(...urls) {
      if (isModule) throw new TypeError("Failed to execute 'importScripts' on 'WorkerGlobalScope': Module scripts don't support importScripts().");
      const resolved = urls.map((u) => {
        const text = N.trustedString(u, 'TrustedScriptURL', 'WorkerGlobalScope importScripts');
        try { return new URL(text, workerUrl).href; } catch (e) {
          throw fail(`Failed to execute 'importScripts' on 'WorkerGlobalScope': The URL '${text}' is invalid.`, 'SyntaxError');
        }
      });
      for (const u of resolved) N.importScript(u);
    });
    handler(P, 'error', { error: true });
    handler(P, 'languagechange');
    handler(P, 'offline');
    handler(P, 'online');
    handler(P, 'rejectionhandled');
    handler(P, 'unhandledrejection');
    if (kind === 'dedicated') {
      def(SP, 'name', { get() { return workerName; } });
      method(SP, 'postMessage', function postMessage(message, options) {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'DedicatedWorkerGlobalScope': 1 argument required, but only 0 present.");
        const { record, ports } = serialize(message, transferArg(options), null);
        N.parentPost(record, ports.map((p) => PORTS.get(p).id));
        for (const p of ports) shipLocal(p);
      });
      method(SP, 'close', function close() { closing = true; N.close(); });
      handler(SP, 'message');
      handler(SP, 'messageerror');
      global('DedicatedWorkerGlobalScope', Scope);
    } else if (kind === 'shared') {
      def(SP, 'name', { get() { return workerName; } });
      method(SP, 'close', function close() { closing = true; N.close(); });
      handler(SP, 'connect');
      global('SharedWorkerGlobalScope', Scope);
    } else {
      global('ServiceWorkerGlobalScope', Scope);
      if (typeof serviceScope === 'function') serviceScope(SP, scope);
    }
    global('WorkerGlobalScope', WorkerGlobalScope);
    global('WorkerLocation', WorkerLocation);
    global('WorkerNavigator', WorkerNavigator);
    if (kind === 'service') {
      // Not exposed to service workers.
      for (const k of ['Worker', 'XMLHttpRequest', 'XMLHttpRequestEventTarget', 'XMLHttpRequestUpload']) delete G[k];
      for (const k of ['createObjectURL', 'revokeObjectURL']) delete G.URL[k];
    }
  });

  // ------------------------------------------------------------ service workers

  // https://w3c.github.io/ServiceWorker/ — the registry, lifecycle and fetch
  // dispatch are in service.rs; these objects mirror its snapshots
  // (worker: [id, scriptURL, state]; registration: [id, scope,
  // updateViaCache, installing, waiting, active]).

  const SWS = new WeakMap();
  const swById = new Map();
  class ServiceWorker extends EventTarget {
    constructor(token) { if (token !== KEY) illegal(); super(); }
    get scriptURL() { return brand(SWS, this, 'ServiceWorker').scriptURL; }
    get state() { return brand(SWS, this, 'ServiceWorker').state; }
    postMessage(message, options) {
      const s = brand(SWS, this, 'ServiceWorker');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'ServiceWorker': 1 argument required, but only 0 present.");
      if (s.state === 'redundant') throw fail('The service worker is redundant.', 'InvalidStateError');
      const { record, ports } = serialize(message, transferArg(options), null);
      N.swPost(s.id, record, ports.map((p) => PORTS.get(p).id));
      for (const p of ports) shipLocal(p);
    }
  }
  tag(ServiceWorker, 'ServiceWorker');
  handler(ServiceWorker.prototype, 'statechange');
  handler(ServiceWorker.prototype, 'error');

  function workerFor(snap) {
    if (!snap) return null;
    let w = swById.get(snap[0]);
    if (!w) {
      w = new ServiceWorker(KEY);
      SWS.set(w, { id: snap[0], scriptURL: snap[1], state: snap[2] });
      swById.set(snap[0], w);
    }
    return w;
  }
  // Updates a worker's state; returns it if it changed (statechange due).
  function setWorkerState(w, state) {
    const s = SWS.get(w);
    if (!s || s.state === state) return null;
    s.state = state;
    return w;
  }

  const REGS = new WeakMap();
  const regById = new Map();
  const jobs = new Map();
  // https://w3c.github.io/ServiceWorker/#navigationpreloadmanager
  const NPM = new WeakMap();
  const preloadCall = (m, op, extra) => new Promise((resolve) => {
    const s = brand(NPM, m, 'NavigationPreloadManager');
    resolve(extra === undefined ? N.swCall(op, s.reg) : N.swCall(op, s.reg, extra));
  });
  class NavigationPreloadManager {
    constructor(token, reg) { if (token !== KEY) illegal(); NPM.set(this, { reg }); }
    enable() { return preloadCall(this, 'preloadEnable').then(() => undefined); }
    disable() { return preloadCall(this, 'preloadDisable').then(() => undefined); }
    setHeaderValue(value) {
      const v = String(value);
      // A header value: no CR, LF or NUL, no leading/trailing whitespace.
      if (/[\r\n\0]/.test(v) || v !== v.replace(/^[ \t]+|[ \t]+$/g, '')) {
        return Promise.reject(new TypeError("Failed to execute 'setHeaderValue' on 'NavigationPreloadManager': The string provided is not a valid HTTP header field value."));
      }
      return preloadCall(this, 'preloadHeader', v).then(() => undefined);
    }
    getState() {
      return preloadCall(this, 'preloadState').then((st) => ({ enabled: st[0], headerValue: st[1] }));
    }
  }
  tag(NavigationPreloadManager, 'NavigationPreloadManager');
  class ServiceWorkerRegistration extends EventTarget {
    constructor(token) { if (token !== KEY) illegal(); super(); }
    get installing() { return brand(REGS, this, 'ServiceWorkerRegistration').installing; }
    get waiting() { return brand(REGS, this, 'ServiceWorkerRegistration').waiting; }
    get active() { return brand(REGS, this, 'ServiceWorkerRegistration').active; }
    get scope() { return brand(REGS, this, 'ServiceWorkerRegistration').scope; }
    get updateViaCache() { return brand(REGS, this, 'ServiceWorkerRegistration').updateViaCache; }
    get navigationPreload() {
      const s = brand(REGS, this, 'ServiceWorkerRegistration');
      return s.preload || (s.preload = new NavigationPreloadManager(KEY, s.id));
    }
    update() {
      const s = brand(REGS, this, 'ServiceWorkerRegistration');
      if (AGENT === 'service' && s.installing && SWS.get(s.installing).id === selfVersion()) {
        return Promise.reject(fail('The installing worker cannot update its registration.', 'InvalidStateError'));
      }
      return new Promise((resolve, reject) => {
        const token = N.swCall('update', s.id);
        jobs.set(token, { resolve: (r) => resolve(r), reject });
      });
    }
    unregister() {
      const s = brand(REGS, this, 'ServiceWorkerRegistration');
      return Promise.resolve(N.swCall('unregister', s.id));
    }
    getNotifications() { return Promise.resolve([]); }
    showNotification() { return Promise.reject(new TypeError('Notifications are not supported.')); }
  }
  tag(ServiceWorkerRegistration, 'ServiceWorkerRegistration');
  handler(ServiceWorkerRegistration.prototype, 'updatefound');

  // Applies a registration snapshot: attributes first, then `updatefound`
  // (a new installing worker) and `statechange` events.
  function applyRegistration(reg, snap, fire) {
    const s = REGS.get(reg);
    const before = [s.installing, s.waiting, s.active].filter(Boolean);
    const installing = workerFor(snap[3]);
    const waiting = workerFor(snap[4]);
    const active = workerFor(snap[5]);
    const found = installing && installing !== s.installing;
    s.installing = installing;
    s.waiting = waiting;
    s.active = active;
    s.updateViaCache = snap[2];
    const changed = [];
    for (const ws of [snap[3], snap[4], snap[5]]) {
      if (!ws) continue;
      const w = setWorkerState(swById.get(ws[0]), ws[2]);
      if (w) changed.push(w);
    }
    for (const w of before) {
      if (w !== installing && w !== waiting && w !== active) {
        const c = setWorkerState(w, 'redundant');
        if (c) changed.push(c);
      }
    }
    if (!fire) return;
    if (found) N.dispatch(reg, trustedEvent(new Event('updatefound')));
    for (const w of changed) N.dispatch(w, trustedEvent(new Event('statechange')));
  }
  function regFor(snap) {
    if (!snap) return undefined;
    let r = regById.get(snap[0]);
    if (!r) {
      r = new ServiceWorkerRegistration(KEY);
      REGS.set(r, { id: snap[0], scope: snap[1], updateViaCache: snap[2], installing: null, waiting: null, active: null });
      regById.set(snap[0], r);
      applyRegistration(r, snap, false);
    }
    return r;
  }
  const jobDone = (token, snap, name, message) => {
    const job = jobs.get(token);
    if (!job) return;
    jobs.delete(token);
    if (name !== undefined) {
      job.reject(name === 'TypeError' ? new TypeError(message) : fail(message, name));
    } else {
      const known = snap && regById.has(snap[0]);
      const reg = snap ? regFor(snap) : undefined;
      job.resolve(reg);
      // The page learns of the new worker once it has the registration.
      if (reg && !known && REGS.get(reg).installing) {
        N.queueTask(() => N.dispatch(reg, trustedEvent(new Event('updatefound'))));
      }
    }
  };

  // ServiceWorkerContainer (Window).
  let container = null;
  let clientInfo = null;
  let controller = null;
  let readyPromise = null;
  let readyResolve = null;
  const docURL = () => { try { return G.document.URL; } catch (e) { return String(G.location); } };
  const baseURL2 = () => { try { return G.document.baseURI; } catch (e) { return docURL(); } };
  // `ready` resolves once this realm's view of the matching registration
  // has an active worker.
  function checkReady() {
    if (!readyResolve) return;
    let snap;
    try { snap = N.swCall('getRegistration', docURL()); } catch (e) { return; }
    const r = snap && regFor(snap);
    if (r && REGS.get(r).active) {
      const resolve = readyResolve;
      readyResolve = null;
      resolve(r);
    }
  }
  const CONTAINERS = new WeakMap();
  class ServiceWorkerContainer extends EventTarget {
    constructor(token) { if (token !== KEY) illegal(); super(); CONTAINERS.set(this, {}); }
    get controller() { brand(CONTAINERS, this); return controller; }
    get ready() {
      brand(CONTAINERS, this);
      if (!readyPromise) {
        readyPromise = new Promise((resolve) => { readyResolve = resolve; });
        checkReady();
      }
      return readyPromise;
    }
    register(scriptURL, options) {
      brand(CONTAINERS, this);
      return new Promise((resolve, reject) => {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'register' on 'ServiceWorkerContainer': 1 argument required, but only 0 present.");
        options = options === undefined || options === null ? {} : options;
        let script;
        const text = N.trustedString(scriptURL, 'TrustedScriptURL', 'ServiceWorkerContainer register');
        try { script = new URL(text, baseURL2()).href; } catch (e) {
          throw new TypeError(`Failed to register a ServiceWorker: The URL '${text}' is invalid.`);
        }
        let scope;
        if (options.scope !== undefined) {
          try { scope = new URL(String(options.scope), baseURL2()).href; } catch (e) {
            throw new TypeError(`Failed to register a ServiceWorker: The scope URL '${options.scope}' is invalid.`);
          }
        }
        const type = options.type === undefined ? 'classic' : String(options.type);
        if (type !== 'classic' && type !== 'module') throw new TypeError(`Failed to register a ServiceWorker: '${type}' is not a valid WorkerType.`);
        const uvc = options.updateViaCache === undefined ? 'imports' : String(options.updateViaCache);
        if (!['imports', 'all', 'none'].includes(uvc)) throw new TypeError(`Failed to register a ServiceWorker: '${uvc}' is not a valid ServiceWorkerUpdateViaCache.`);
        const token = N.swRegister(script, scope, type, uvc);
        jobs.set(token, { resolve, reject });
      });
    }
    getRegistration(clientURL) {
      brand(CONTAINERS, this);
      return new Promise((resolve) => {
        const url = new URL(clientURL === undefined ? '' : String(clientURL), baseURL2()).href;
        resolve(regFor(N.swCall('getRegistration', url)));
      });
    }
    getRegistrations() {
      brand(CONTAINERS, this);
      return new Promise((resolve) => resolve(Array.from(N.swCall('getRegistrations'), regFor)));
    }
    startMessages() { brand(CONTAINERS, this); }
  }
  tag(ServiceWorkerContainer, 'ServiceWorkerContainer');
  handler(ServiceWorkerContainer.prototype, 'controllerchange');
  handler(ServiceWorkerContainer.prototype, 'message');
  handler(ServiceWorkerContainer.prototype, 'messageerror');

  function serviceWorkerContainer() {
    if (!container) {
      container = new ServiceWorkerContainer(KEY);
      clientInfo = N.swCall('client');
      controller = clientInfo ? workerFor(clientInfo[1]) : null;
    }
    return container;
  }
  if (AGENT === 'window') {
    global('ServiceWorker', ServiceWorker);
    global('ServiceWorkerRegistration', ServiceWorkerRegistration);
    global('ServiceWorkerContainer', ServiceWorkerContainer);
    global('NavigationPreloadManager', NavigationPreloadManager);
    if (G.Navigator && G.Navigator.prototype) {
      def(G.Navigator.prototype, 'serviceWorker', {
        get: function serviceWorker() { return G.isSecureContext === false ? undefined : serviceWorkerContainer(); },
      });
    }
    // The top-level document is a client from the start (its controller
    // is the active worker of the matching registration).
    // (After start-up: the agent is attached once the page exists.)
    queueMicrotask(() => {
      try {
        if (!container && /^https?:/.test(docURL()) && G.isSecureContext !== false) serviceWorkerContainer();
      } catch (e) { /* not a client */ }
    });
  }

  // The service worker global scope.
  let selfVersion = () => 0;
  function serviceScope(SP) {
    let regInfo = null;
    const info = () => regInfo || (regInfo = N.swCall('registration'));
    selfVersion = () => { const i = info(); return i && i[1] ? i[1][0] : 0; };
    let hasFetch = false;
    N.setHook('swEvaluated', () => hasFetch);

    // ExtendableEvent (https://w3c.github.io/ServiceWorker/#extendableevent-interface)
    const EXT = new WeakMap();
    class ExtendableEvent extends Event {
      constructor(type, init) {
        if (arguments.length < 1) throw new TypeError("Failed to construct 'ExtendableEvent': 1 argument required, but only 0 present.");
        super(type, init);
        EXT.set(this, { pending: 0, dispatching: false, rejected: false, done: null });
      }
      waitUntil(promise) {
        const s = brand(EXT, this, 'ExtendableEvent');
        if (!this.isTrusted) throw fail('The event is not trusted.', 'InvalidStateError');
        if (!s.dispatching && s.pending === 0) throw fail('The event handler is already finished and no extend lifetime promises are outstanding.', 'InvalidStateError');
        s.pending++;
        Promise.resolve(promise).then(() => {}, () => { s.rejected = true; }).then(() => {
          // Settle after the microtasks of the reaction (async waitUntil).
          queueMicrotask(() => {
            s.pending--;
            if (s.pending === 0 && !s.dispatching && s.done) s.done(!s.rejected);
          });
        });
      }
    }
    tag(ExtendableEvent, 'ExtendableEvent');
    // Dispatches `ev` and calls back once its extend lifetime promises
    // settled (true: none rejected).
    function dispatchExtendable(ev, done) {
      const s = EXT.get(ev);
      s.dispatching = true;
      trustedEvent(ev);
      try { N.dispatch(G, ev); } finally { s.dispatching = false; }
      if (s.pending === 0) done(!s.rejected);
      else s.done = done;
    }
    class InstallEvent extends ExtendableEvent {
      addRoutes() { return Promise.reject(fail('Static routing is not supported.', 'NotSupportedError')); }
    }
    tag(InstallEvent, 'InstallEvent');

    const FEV = new WeakMap();
    class FetchEvent extends ExtendableEvent {
      constructor(type, init) {
        if (arguments.length < 2) throw new TypeError("Failed to construct 'FetchEvent': 2 arguments required.");
        if (!init || !(init.request instanceof Request)) throw new TypeError("Failed to construct 'FetchEvent': required member request is undefined.");
        super(type, init);
        let handledResolve;
        let handledReject;
        const handled = new Promise((res, rej) => { handledResolve = res; handledReject = rej; });
        handled.catch(() => {});
        FEV.set(this, {
          request: init.request,
          clientId: init.clientId === undefined ? '' : String(init.clientId),
          resultingClientId: init.resultingClientId === undefined ? '' : String(init.resultingClientId),
          replacesClientId: init.replacesClientId === undefined ? '' : String(init.replacesClientId),
          preload: init.preloadResponse === undefined ? Promise.resolve(undefined) : init.preloadResponse,
          handled, handledResolve, handledReject, response: null, called: false,
        });
      }
      get request() { return brand(FEV, this, 'FetchEvent').request; }
      get clientId() { return brand(FEV, this, 'FetchEvent').clientId; }
      get resultingClientId() { return brand(FEV, this, 'FetchEvent').resultingClientId; }
      get replacesClientId() { return brand(FEV, this, 'FetchEvent').replacesClientId; }
      get preloadResponse() { return brand(FEV, this, 'FetchEvent').preload; }
      get handled() { return brand(FEV, this, 'FetchEvent').handled; }
      respondWith(r) {
        const s = brand(FEV, this, 'FetchEvent');
        const e = EXT.get(this);
        if (!e.dispatching) throw fail('The fetch event has already been responded to or the handler finished.', 'InvalidStateError');
        if (s.called) throw fail('respondWith() was already called.', 'InvalidStateError');
        this.waitUntil(r);
        s.called = true;
        s.response = Promise.resolve(r);
        this.stopImmediatePropagation();
      }
    }
    tag(FetchEvent, 'FetchEvent');

    const XM = new WeakMap();
    class ExtendableMessageEvent extends ExtendableEvent {
      constructor(type, init) {
        super(type, init);
        init = init || {};
        XM.set(this, {
          data: init.data === undefined ? null : init.data,
          origin: init.origin === undefined ? '' : String(init.origin),
          lastEventId: init.lastEventId === undefined ? '' : String(init.lastEventId),
          source: init.source === undefined ? null : init.source,
          ports: Object.freeze(Array.from(init.ports || [])),
        });
      }
      get data() { return brand(XM, this).data; }
      get origin() { return brand(XM, this).origin; }
      get lastEventId() { return brand(XM, this).lastEventId; }
      get source() { return brand(XM, this).source; }
      get ports() { return brand(XM, this).ports; }
    }
    tag(ExtendableMessageEvent, 'ExtendableMessageEvent');

    // Clients (https://w3c.github.io/ServiceWorker/#clients-interface)
    const CL = new WeakMap();
    class Client {
      constructor(token, snap) { if (token !== KEY) illegal(); CL.set(this, snap); }
      get id() { return brand(CL, this, 'Client')[0]; }
      get url() { return brand(CL, this, 'Client')[1]; }
      get type() { return brand(CL, this, 'Client')[2]; }
      get frameType() { return brand(CL, this, 'Client')[3]; }
      get lifecycleState() { return 'active'; }
      postMessage(message, options) {
        const snap = brand(CL, this, 'Client');
        if (arguments.length < 1) throw new TypeError("Failed to execute 'postMessage' on 'Client': 1 argument required, but only 0 present.");
        const { record, ports } = serialize(message, transferArg(options), null);
        N.swClientPost(snap[0], record, ports.map((p) => PORTS.get(p).id));
        for (const p of ports) shipLocal(p);
      }
    }
    tag(Client, 'Client');
    class WindowClient extends Client {
      get focused() { return brand(CL, this, 'WindowClient')[4]; }
      get visibilityState() { return brand(CL, this, 'WindowClient')[5]; }
      get ancestorOrigins() { return Object.freeze([]); }
      focus() { return Promise.reject(fail('Not allowed to focus a window.', 'InvalidAccessError')); }
      navigate() { return Promise.reject(new TypeError('Client navigation is not supported.')); }
    }
    tag(WindowClient, 'WindowClient');
    const clientFor = (snap) => (snap ? new (snap[2] === 'window' ? WindowClient : Client)(KEY, snap) : undefined);
    class Clients {
      constructor(token) { if (token !== KEY) illegal(); }
      get(id) {
        return new Promise((resolve) => resolve(clientFor(N.swClients('get', String(id)))));
      }
      matchAll(options) {
        options = options || {};
        const type = options.type === undefined ? 'window' : String(options.type);
        if (!['window', 'worker', 'sharedworker', 'all'].includes(type)) {
          return Promise.reject(new TypeError(`'${type}' is not a valid ClientType.`));
        }
        return new Promise((resolve) => resolve(Array.from(N.swClients('matchAll', !!options.includeUncontrolled, type), clientFor)));
      }
      openWindow(url) {
        return new Promise((resolve, reject) => {
          let href;
          try { href = new URL(String(url), G.location.href).href; } catch (e) { reject(new TypeError('Invalid URL')); return; }
          if (!N.swClients('openWindow', href)) { reject(new TypeError('Cannot open a window.')); return; }
          resolve(null);
        });
      }
      claim() {
        return new Promise((resolve) => { N.swCall('claim'); resolve(); });
      }
    }
    tag(Clients, 'Clients');
    const clients = new Clients(KEY);

    def(SP, 'clients', { get() { return clients; } });
    def(SP, 'registration', { get() { const i = info(); return i ? regFor(i[0]) || null : null; } });
    def(SP, 'serviceWorker', { get() { const i = info(); return i ? workerFor(i[1]) : null; } });
    method(SP, 'skipWaiting', function skipWaiting() {
      return new Promise((resolve) => { N.swCall('skipWaiting'); resolve(); });
    });
    handler(SP, 'install');
    handler(SP, 'activate');
    handler(SP, 'message');
    handler(SP, 'messageerror');
    // The fetch handler is noted while the script is evaluated.
    const fetchSlot = new WeakMap();
    def(SP, 'onfetch', {
      get() { return fetchSlot.get(this) || null; },
      set(v) {
        const old = fetchSlot.get(this);
        if (old) this.removeEventListener('fetch', old);
        if (typeof v === 'function') { hasFetch = true; fetchSlot.set(this, v); this.addEventListener('fetch', v); } else fetchSlot.delete(this);
      },
    });
    const addListener = EventTarget.prototype.addEventListener;
    method(SP, 'addEventListener', function addEventListener(type, listener, options) {
      if (String(type) === 'fetch' && listener) hasFetch = true;
      return addListener.call(this, type, listener, options);
    });
    for (const [n, C] of [['ExtendableEvent', ExtendableEvent], ['InstallEvent', InstallEvent], ['FetchEvent', FetchEvent],
      ['ExtendableMessageEvent', ExtendableMessageEvent], ['Client', Client], ['WindowClient', WindowClient],
      ['Clients', Clients], ['ServiceWorker', ServiceWorker], ['ServiceWorkerRegistration', ServiceWorkerRegistration],
      ['NavigationPreloadManager', NavigationPreloadManager]]) global(n, C);

    const flatHeaders = (h) => { const out = []; for (const [k, v] of h) out.push(k, v); return out; };
    function makeRequest(r, navigate) {
      const [method, url, headers, body, mode, credentials] = r;
      const init = { method, credentials: credentials || 'same-origin' };
      const h = new Headers();
      for (let i = 0; i + 1 < headers.length; i += 2) { try { h.append(headers[i], headers[i + 1]); } catch (e) { /* forbidden */ } }
      init.headers = h;
      if (body !== null && method !== 'GET' && method !== 'HEAD') init.body = body;
      init.mode = navigate || mode === 'navigate' ? 'same-origin' : (mode || 'cors');
      const req = new Request(url, init);
      if (navigate) {
        Object.defineProperty(req, 'mode', { value: 'navigate', configurable: true });
        Object.defineProperty(req, 'destination', { value: 'document', configurable: true });
      }
      return req;
    }

    // Navigation preload responses waiting for their fetch event: token →
    // resolve.
    const preloads = new Map();
    serviceDeliverImpl = function (kind, id, a, b, c, d) {
      switch (kind) {
        case 'sw-preload': {
          const resolve = preloads.get(id);
          if (!resolve) return;
          preloads.delete(id);
          if (!a) { resolve(undefined); return; }
          const [status, statusText, headers, body, url] = a;
          const h = new Headers();
          for (let i = 0; i + 1 < headers.length; i += 2) { try { h.append(headers[i], headers[i + 1]); } catch (e) { /* forbidden */ } }
          const nullBody = status === 101 || status === 204 || status === 205 || status === 304;
          let r;
          try { r = new Response(nullBody ? null : body, { status, statusText, headers: h }); } catch (e) { resolve(undefined); return; }
          try { Object.defineProperty(r, 'url', { value: url, configurable: true }); } catch (e) { /* keep */ }
          resolve(r);
          return;
        }
        case 'sw-lifecycle': {
          const ev = a === 'install' ? new InstallEvent('install') : new ExtendableEvent(a);
          dispatchExtendable(ev, (ok) => N.swDone(id, ok));
          return;
        }
        case 'sw-fetch': {
          let request;
          try { request = makeRequest(a, c); } catch (e) { N.swRespond(id, null); return; }
          const [resultingClientId, preload] = d;
          const init = { request, clientId: b, resultingClientId, cancelable: true };
          if (preload) init.preloadResponse = new Promise((resolve) => preloads.set(id, resolve));
          const ev = new FetchEvent('fetch', init);
          const s = FEV.get(ev);
          dispatchExtendable(ev, () => {});
          if (!s.called) {
            s.handledReject(fail('The event was not handled.', 'NetworkError'));
            N.swRespond(id, ev.defaultPrevented ? 'The fetch event was canceled.' : null);
            return;
          }
          s.response.then((r) => {
            if (!(r instanceof Response)) throw new TypeError('respondWith() needs a Response.');
            if (r.type === 'error') throw new TypeError('respondWith() got a network error.');
            if (r.bodyUsed) throw new TypeError('The response body is already used.');
            return r.arrayBuffer().then((body) => {
              N.swRespond(id, [r.status, r.statusText, flatHeaders(r.headers), body, r.url || request.url,
                r.type === 'default' ? 'basic' : r.type, r.redirected, r]);
              s.handledResolve();
            });
          }).catch((e) => {
            s.handledReject(e);
            N.swRespond(id, 'respondWith() failed: ' + e);
          });
          return;
        }
        case 'sw-message': {
          const ports = Array.from(b || [], portFor);
          let data;
          try { data = deserialize(a, ports); } catch (e) {
            dispatchExtendable(new ExtendableMessageEvent('messageerror', { source: clientFor(c) || null }), () => {});
            return;
          }
          const ev = new ExtendableMessageEvent('message', { data, ports, source: clientFor(c) || null, origin: G.location.origin });
          dispatchExtendable(ev, () => {});
          return;
        }
        default:
      }
    };
  }

  // Service worker deliveries common to window and service worker realms.
  let serviceDeliverImpl = null;
  function serviceDeliver(kind, id, a, b, c, d) {
    switch (kind) {
      case 'sw-job':
        jobDone(id, a, b, c);
        return;
      case 'sw-registration': {
        const reg = regById.get(a[0]);
        if (reg) applyRegistration(reg, a, true);
        else {
          // Workers this realm knows still get their state changes.
          for (const ws of [a[3], a[4], a[5]]) {
            const w = ws && swById.get(ws[0]);
            if (w && setWorkerState(w, ws[2])) N.dispatch(w, trustedEvent(new Event('statechange')));
          }
        }
        checkReady();
        return;
      }
      case 'sw-controller':
        controller = workerFor(a);
        if (container) N.dispatch(container, trustedEvent(new Event('controllerchange')));
        return;
      case 'sw-client-message': {
        if (!container) serviceWorkerContainer();
        const ports = Array.from(b || [], portFor);
        let data;
        const source = workerFor(c);
        try { data = deserialize(a, ports); } catch (e) {
          N.dispatch(container, messageEvent('messageerror', { data: null, source }));
          return;
        }
        N.dispatch(container, messageEvent('message', { data, ports, source, origin: new URL(c[1]).origin }));
        return;
      }
      case 'sw-unregistered':
        return;
      default:
        if (serviceDeliverImpl) serviceDeliverImpl(kind, id, a, b, c, d);
    }
  }
})
