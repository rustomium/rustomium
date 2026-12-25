// Storage APIs (see storage.rs): Web Storage (`localStorage`,
// `sessionStorage`, `StorageEvent`), IndexedDB, the Cache API (`caches`) and
// `navigator.storage`. Data lives in the storage service, reached through
// the natives `N` (synchronous calls for Web Storage, the Cache API and
// quotas; posted requests whose results come back through the
// `storageEvent` hook for IndexedDB). Runs once per window realm.
//
// Specs: https://html.spec.whatwg.org/multipage/webstorage.html
//        https://w3c.github.io/IndexedDB/
//        https://w3c.github.io/ServiceWorker/#cache-objects
//        https://storage.spec.whatwg.org/
(function (N) {
  'use strict';
  const G = globalThis;
  const { def } = N.shared;
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (name, msg) => new DOMException(msg, name);
  const TOKEN = {};
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const S = new WeakMap();
  const st = (o, what) => {
    const s = S.get(o);
    if (!s || (what && s.kind !== what)) throw new TypeError('Illegal invocation');
    return s;
  };
  const DOC = N.nextId();
  const unwrap = (r) => {
    if (r[0]) return r[1];
    throw fail(r[1], r[2]);
  };
  const toStr = Object.prototype.toString;
  const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
  const abSlice = ArrayBuffer.prototype.slice;
  const abByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  const abDetached = (Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached') || {}).get;
  const taProto = Object.getPrototypeOf(Uint8Array.prototype);
  const taTag = Object.getOwnPropertyDescriptor(taProto, Symbol.toStringTag).get;
  const TYPED = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array',
    'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array'];
  const queueTask = (f, ...args) => N.queueTask(f, ...args);
  const enforceRange = (v, what) => {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(`${what} is not a finite number.`);
    const t = Math.trunc(n);
    if (t < 0 || t > Number.MAX_SAFE_INTEGER) throw new TypeError(`${what} is outside the valid range.`);
    return t;
  };

  // ============================================================ Web Storage

  // Without a storage backend (embedders without a storage service), the
  // areas fall back to per-document memory so pages keep working.
  const fallback = { local: new Map(), session: new Map() };
  function area(o) { return st(o, 'storage'); }
  function areaCall(o, op, a, b) {
    const s = area(o);
    if (!N.available()) {
      const m = fallback[s.area];
      switch (op) {
        case 'length': return m.size;
        case 'key': { const k = [...m.keys()].sort()[a]; return k === undefined ? null : k; }
        case 'get': return m.has(a) ? m.get(a) : null;
        case 'keys': return [...m.keys()].sort();
        case 'set': m.set(a, b); return undefined;
        case 'remove': m.delete(a); return undefined;
        default: m.clear(); return undefined;
      }
    }
    const origin = N.origin();
    if (origin === 'null') throw fail('SecurityError', 'Access is denied for this document.');
    // (Only the events of changes name the document.)
    let url = '';
    if (op === 'set' || op === 'remove' || op === 'clear') {
      try { url = String(G.location.href); } catch (e) { /* detached */ }
    }
    return unwrap(N.storage(origin, s.area, op, a, b, url, DOC));
  }
  const keyString = (k) => String(k);

  class Storage {
    constructor() { illegal(); }
    get length() { return areaCall(this, 'length'); }
    key(index) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'key' on 'Storage': 1 argument required, but only 0 present.");
      const i = Number(index) >>> 0;
      return areaCall(this, 'key', i);
    }
    getItem(key) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getItem' on 'Storage': 1 argument required, but only 0 present.");
      return areaCall(this, 'get', keyString(key));
    }
    setItem(key, value) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'setItem' on 'Storage': 2 arguments required, but only ${arguments.length} present.`);
      areaCall(this, 'set', keyString(key), String(value));
    }
    removeItem(key) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'removeItem' on 'Storage': 1 argument required, but only 0 present.");
      areaCall(this, 'remove', keyString(key));
    }
    clear() { areaCall(this, 'clear'); }
  }
  tag(Storage, 'Storage');
  for (const k of ['key', 'getItem', 'setItem', 'removeItem', 'clear', 'length']) {
    const d = Object.getOwnPropertyDescriptor(Storage.prototype, k);
    d.enumerable = true;
    Object.defineProperty(Storage.prototype, k, d);
  }
  global('Storage', Storage);

  // Named properties (https://webidl.spec.whatwg.org/#legacy-platform-object-abstract-ops):
  // a key is visible unless it is on the prototype chain or an own property.
  function makeArea(name) {
    const target = Object.create(Storage.prototype);
    let proxy;
    const visible = (p) => typeof p === 'string' && !(p in Storage.prototype) && !Reflect.getOwnPropertyDescriptor(target, p) &&
      areaCall(proxy, 'get', p) !== null;
    proxy = new Proxy(target, {
      get(t, p, receiver) {
        if (typeof p === 'string' && !(p in t)) {
          const v = areaCall(proxy, 'get', p);
          if (v !== null) return v;
        }
        return Reflect.get(t, p, receiver);
      },
      set(t, p, v, receiver) {
        if (typeof p === 'string' && receiver === proxy) {
          areaCall(proxy, 'set', p, String(v));
          return true;
        }
        return Reflect.set(t, p, v, receiver === proxy ? t : receiver);
      },
      has(t, p) { return visible(p) || Reflect.has(t, p); },
      deleteProperty(t, p) {
        if (visible(p)) {
          areaCall(proxy, 'remove', p);
          return true;
        }
        return Reflect.deleteProperty(t, p);
      },
      ownKeys(t) {
        const names = areaCall(proxy, 'keys');
        const own = Reflect.ownKeys(t).filter((k) => !names.includes(k));
        return names.concat(own);
      },
      getOwnPropertyDescriptor(t, p) {
        if (visible(p)) return { value: areaCall(proxy, 'get', p), writable: true, enumerable: true, configurable: true };
        return Reflect.getOwnPropertyDescriptor(t, p);
      },
      defineProperty(t, p, desc) {
        if (typeof p === 'string') {
          if ('get' in desc || 'set' in desc) return false;
          areaCall(proxy, 'set', p, String(desc.value));
          return true;
        }
        return Reflect.defineProperty(t, p, desc);
      },
      getPrototypeOf() { return Storage.prototype; },
      setPrototypeOf(t, proto) { return proto === Storage.prototype; },
      preventExtensions() { return false; },
    });
    const state = { kind: 'storage', area: name };
    S.set(proxy, state);
    S.set(target, state);
    return proxy;
  }
  const local = makeArea('local');
  const session = makeArea('session');
  const checkOrigin = () => {
    if (N.available() && N.origin() === 'null') throw fail('SecurityError', "Failed to read the 'localStorage' property from 'Window': Access is denied for this document.");
  };
  def(G, 'localStorage', { get: function localStorage() { checkOrigin(); return local; } });
  def(G, 'sessionStorage', { get: function sessionStorage() { checkOrigin(); return session; } });

  // https://html.spec.whatwg.org/multipage/webstorage.html#the-storageevent-interface
  const SE = new WeakMap();
  class StorageEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'StorageEvent': 1 argument required, but only 0 present.");
      init = init === undefined || init === null ? {} : init;
      super(type, init);
      const area = init.storageArea === undefined ? null : init.storageArea;
      if (area !== null && !S.has(area)) throw new TypeError("Failed to construct 'StorageEvent': member storageArea is not of type Storage.");
      SE.set(this, {
        key: init.key === undefined || init.key === null ? null : String(init.key),
        oldValue: init.oldValue === undefined || init.oldValue === null ? null : String(init.oldValue),
        newValue: init.newValue === undefined || init.newValue === null ? null : String(init.newValue),
        url: init.url === undefined ? '' : String(init.url),
        storageArea: area,
      });
    }
    get key() { return SE.get(this).key; }
    get oldValue() { return SE.get(this).oldValue; }
    get newValue() { return SE.get(this).newValue; }
    get url() { return SE.get(this).url; }
    get storageArea() { return SE.get(this).storageArea; }
    initStorageEvent(type, bubbles = false, cancelable = false, key = null, oldValue = null, newValue = null, url = '', storageArea = null) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'initStorageEvent' on 'StorageEvent': 1 argument required, but only 0 present.");
      if (this.eventPhase !== 0) return;
      this.initEvent(type, bubbles, cancelable);
      SE.set(this, {
        key: key === null ? null : String(key),
        oldValue: oldValue === null ? null : String(oldValue),
        newValue: newValue === null ? null : String(newValue),
        url: String(url),
        storageArea: storageArea === null || S.has(storageArea) ? storageArea : null,
      });
    }
  }
  tag(StorageEvent, 'StorageEvent');
  global('StorageEvent', StorageEvent);

  function storageChanged(origin, areaName, key, oldValue, newValue, url, source) {
    if (source === DOC || N.origin() !== origin) return;
    G.dispatchEvent(new StorageEvent('storage', {
      key, oldValue, newValue, url, storageArea: areaName === 'local' ? local : session,
    }));
  }

  // ============================================================ structured clone

  // Serializes into the format of rustomium_storage::idb::value. Blobs are
  // read asynchronously: they are holes filled in by `finish`.
  class Writer {
    constructor() {
      this.parts = [];
      this.buf = new Uint8Array(256);
      this.view = new DataView(this.buf.buffer);
      this.len = 0;
      this.memory = new Map();
      this.blobs = [];
      this.u8(1);
    }
    reserve(n) {
      if (this.len + n <= this.buf.length) return;
      let size = this.buf.length * 2;
      while (size < this.len + n) size *= 2;
      const b = new Uint8Array(size);
      b.set(this.buf.subarray(0, this.len));
      this.buf = b;
      this.view = new DataView(b.buffer);
    }
    u8(v) { this.reserve(1); this.buf[this.len++] = v; }
    u32(v) { this.reserve(4); this.view.setUint32(this.len, v, true); this.len += 4; }
    f64(v) { this.reserve(8); this.view.setFloat64(this.len, v, true); this.len += 8; }
    str(s) {
      this.u32(s.length);
      this.reserve(s.length * 2);
      for (let i = 0; i < s.length; i++) {
        this.view.setUint16(this.len, s.charCodeAt(i), true);
        this.len += 2;
      }
    }
    bytes(b) {
      this.u32(b.length);
      this.reserve(b.length);
      this.buf.set(b, this.len);
      this.len += b.length;
    }
    hole(blob) {
      this.parts.push(this.buf.slice(0, this.len));
      this.parts.push({ blob });
      this.blobs.push(blob);
      this.buf = new Uint8Array(256);
      this.view = new DataView(this.buf.buffer);
      this.len = 0;
    }
    // The bytes, with `blobBytes` (a Map blob → Uint8Array) for holes.
    finish(blobBytes) {
      const parts = this.parts.concat([this.buf.slice(0, this.len)]);
      const chunks = [];
      for (const p of parts) {
        if (p instanceof Uint8Array) chunks.push(p);
        else {
          const b = (blobBytes && blobBytes.get(p.blob)) || new Uint8Array(0);
          const h = new Uint8Array(4);
          new DataView(h.buffer).setUint32(0, b.length, true);
          chunks.push(h, b);
        }
      }
      let n = 0;
      for (const c of chunks) n += c.length;
      const out = new Uint8Array(n);
      let o = 0;
      for (const c of chunks) { out.set(c, o); o += c.length; }
      return out;
    }
  }

  const isBlob = (v) => typeof G.Blob === 'function' && v instanceof G.Blob;
  const isFile = (v) => typeof G.File === 'function' && v instanceof G.File;

  function serializeValue(w, v) {
    const t = typeof v;
    if (v === undefined) return w.u8(0x00);
    if (v === null) return w.u8(0x01);
    if (t === 'boolean') return w.u8(v ? 0x03 : 0x02);
    if (t === 'number') { w.u8(0x04); return w.f64(v); }
    if (t === 'string') { w.u8(0x05); return w.str(v); }
    if (t === 'bigint') { w.u8(0x06); return w.str(v.toString()); }
    if (t === 'symbol') throw fail('DataCloneError', 'Symbol values cannot be cloned.');
    if (w.memory.has(v)) { w.u8(0x07); return w.u32(w.memory.get(v)); }
    if (t === 'function') throw fail('DataCloneError', 'A function could not be cloned.');
    const id = w.memory.size;
    const remember = () => w.memory.set(v, id);
    if (ArrayBuffer.isView(v)) {
      const name = taTag.call(v);
      remember();
      if (name && TYPED.includes(name)) {
        w.u8(0x15);
        w.u8(TYPED.indexOf(name));
        serializeValue(w, v.buffer);
        w.u32(v.byteOffset);
        return w.u32(v.length);
      }
      w.u8(0x16);
      serializeValue(w, v.buffer);
      w.u32(v.byteOffset);
      return w.u32(v.byteLength);
    }
    const kind = toStr.call(v);
    switch (kind) {
      case '[object ArrayBuffer]': {
        if (abDetached && abDetached.call(v)) throw fail('DataCloneError', 'An ArrayBuffer is detached and could not be cloned.');
        remember();
        w.u8(0x14);
        return w.bytes(new Uint8Array(abSlice.call(v, 0)));
      }
      case '[object Date]': remember(); w.u8(0x12); return w.f64(Date.prototype.getTime.call(v));
      case '[object RegExp]': remember(); w.u8(0x13); w.str(v.source); return w.str(v.flags);
      case '[object Boolean]': remember(); w.u8(0x19); return w.u8(Boolean.prototype.valueOf.call(v) ? 1 : 0);
      case '[object Number]': remember(); w.u8(0x1A); return w.f64(Number.prototype.valueOf.call(v));
      case '[object String]': remember(); w.u8(0x1B); return w.str(String.prototype.valueOf.call(v));
      case '[object BigInt]': remember(); w.u8(0x1F); return w.str(BigInt.prototype.valueOf.call(v).toString());
      case '[object Map]': {
        remember();
        const entries = [];
        Map.prototype.forEach.call(v, (val, k) => entries.push([k, val]));
        w.u8(0x17);
        w.u32(entries.length);
        for (const [k, val] of entries) { serializeValue(w, k); serializeValue(w, val); }
        return;
      }
      case '[object Set]': {
        remember();
        const items = [];
        Set.prototype.forEach.call(v, (val) => items.push(val));
        w.u8(0x18);
        w.u32(items.length);
        for (const val of items) serializeValue(w, val);
        return;
      }
      case '[object Error]': {
        remember();
        const name = v.name;
        const known = ['Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError', 'URIError'];
        w.u8(0x1C);
        w.str(known.includes(name) ? name : 'Error');
        const desc = Object.getOwnPropertyDescriptor(v, 'message');
        return w.str(desc && 'value' in desc ? String(desc.value) : '');
      }
      case '[object Array]': {
        remember();
        const keys = Object.keys(v);
        w.u8(0x11);
        w.u32(v.length >>> 0);
        const props = [];
        for (const k of keys) if (hasOwn(v, k)) props.push(k);
        w.u32(props.length);
        for (const k of props) { w.str(k); serializeValue(w, v[k]); }
        return;
      }
      default:
        break;
    }
    if (typeof G.DOMException === 'function' && v instanceof G.DOMException) {
      remember();
      w.u8(0x20);
      w.str(String(v.message));
      return w.str(String(v.name));
    }
    // ImageData / ImageBitmap (the canvas.js clone hook, once loaded).
    // (No ImageData exists before the canvas prelude is loaded.)
    const canvas = G.__rustomiumCanvasClone;
    const cf = canvas && canvas.serialize(v, false);
    if (cf) {
      remember();
      if (cf[0] === 'imgdata') {
        w.u8(0x21); w.u32(cf[1]); w.u32(cf[2]); w.str(cf[3]);
        return w.bytes(new Uint8Array(cf[4]));
      }
      w.u8(0x22); w.u32(cf[1]); w.u32(cf[2]);
      return w.bytes(new Uint8Array(cf[3]));
    }
    // Points, rectangles, quads and matrices: their name and numbers.
    const geo = N.shared.geometry.serialize(v);
    if (geo) {
      remember();
      w.u8(0x26);
      w.str(geo[0]);
      w.u32(geo.length - 1);
      for (let i = 1; i < geo.length; i++) w.f64(geo[i]);
      return;
    }
    // CryptoKey: its sealed slots (crypto.js), as opaque bytes.
    const sealed = G.__rustomiumCryptoClone && G.__rustomiumCryptoClone.serialize(v);
    if (sealed) {
      remember();
      w.u8(0x24);
      return w.bytes(new Uint8Array(N.sealedBytes(sealed)));
    }
    // FileSystemHandle (fs.js's clone hook; none exists before it ran).
    const fsh = G.__rustomiumFsClone && G.__rustomiumFsClone.serialize(v);
    if (fsh) {
      remember();
      w.u8(0x25);
      return w.str(fsh);
    }
    const fileList = G.__rustomiumFileList;
    if (fileList && fileList.is(v)) {
      remember();
      const items = fileList.items(v);
      w.u8(0x23);
      w.u32(items.length);
      for (const f of items) serializeValue(w, f);
      return;
    }
    if (isBlob(v)) {
      remember();
      if (isFile(v)) {
        w.u8(0x1E);
        w.str(String(v.name));
        w.str(String(v.type));
        w.f64(Number(v.lastModified));
      } else {
        w.u8(0x1D);
        w.str(String(v.type));
      }
      return w.hole(v);
    }
    if (kind !== '[object Object]' || (typeof G.Node === 'function' && v instanceof G.Node) || v === G || v instanceof EventTarget) {
      throw fail('DataCloneError', `${kind.slice(8, -1)} object could not be cloned.`);
    }
    remember();
    const keys = Object.keys(v);
    w.u8(0x10);
    // The property count is patched in afterwards: getters run (and may
    // change what is enumerable) while serializing.
    const start = writerLen(w);
    w.u32(0);
    let count = 0;
    for (const k of keys) {
      if (!hasOwn(v, k)) continue;
      const val = v[k];
      w.str(k);
      serializeValue(w, val);
      count++;
    }
    patchCount(w, start, count);
  }

  // Bytes written so far (blob holes move earlier bytes into `parts`).
  const writerLen = (w) => {
    let n = 0;
    for (const p of w.parts) if (p instanceof Uint8Array) n += p.length;
    return n + w.len;
  };
  // Writes a u32 at absolute offset `at`.
  function patchCount(w, at, count) {
    let base = 0;
    for (const p of w.parts) {
      if (!(p instanceof Uint8Array)) continue;
      if (at < base + p.length) {
        new DataView(p.buffer, p.byteOffset).setUint32(at - base, count, true);
        return;
      }
      base += p.length;
    }
    w.view.setUint32(at - base, count, true);
  }

  // Serializes `value`; returns the writer (bytes via finish()).
  function serialize(value) {
    const w = new Writer();
    serializeValue(w, value);
    return w;
  }

  class Reader {
    constructor(bytes) {
      this.b = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
      this.v = new DataView(this.b.buffer, this.b.byteOffset, this.b.byteLength);
      this.p = 0;
      this.memory = [];
    }
    need(n) { if (this.p + n > this.b.length) throw fail('DataCloneError', 'Invalid serialized data.'); }
    u8() { this.need(1); return this.b[this.p++]; }
    u32() { this.need(4); const x = this.v.getUint32(this.p, true); this.p += 4; return x; }
    f64() { this.need(8); const x = this.v.getFloat64(this.p, true); this.p += 8; return x; }
    str() {
      const n = this.u32();
      this.need(n * 2);
      let s = '';
      const CH = 4096;
      for (let i = 0; i < n; i += CH) {
        const units = [];
        for (let j = i; j < Math.min(n, i + CH); j++) units.push(this.v.getUint16(this.p + j * 2, true));
        s += String.fromCharCode.apply(null, units);
      }
      this.p += n * 2;
      return s;
    }
    bytes() { const n = this.u32(); this.need(n); const b = this.b.slice(this.p, this.p + n); this.p += n; return b; }
  }

  function deserialize(bytes) {
    const r = new Reader(bytes);
    if (r.u8() !== 1) throw fail('DataCloneError', 'Invalid serialized data.');
    return readValue(r, 0);
  }
  function readValue(r, depth) {
    if (depth > 10000) throw fail('DataCloneError', 'Invalid serialized data.');
    const t = r.u8();
    switch (t) {
      case 0x00: return undefined;
      case 0x01: return null;
      case 0x02: return false;
      case 0x03: return true;
      case 0x04: return r.f64();
      case 0x05: return r.str();
      case 0x06: return BigInt(r.str());
      case 0x07: return r.memory[r.u32()];
      default: break;
    }
    const id = r.memory.length;
    r.memory.push(undefined);
    let out;
    switch (t) {
      case 0x10: {
        out = {};
        r.memory[id] = out;
        const n = r.u32();
        for (let i = 0; i < n; i++) {
          const k = r.str();
          out[k] = readValue(r, depth + 1);
        }
        return out;
      }
      case 0x11: {
        const len = r.u32();
        out = new Array(len);
        r.memory[id] = out;
        const n = r.u32();
        for (let i = 0; i < n; i++) {
          const k = r.str();
          out[k] = readValue(r, depth + 1);
        }
        return out;
      }
      case 0x12: out = new Date(r.f64()); break;
      case 0x13: { const src = r.str(); const flags = r.str(); out = new RegExp(src, flags); break; }
      case 0x14: out = r.bytes().buffer; break;
      case 0x15: {
        const kind = r.u8();
        const buf = readValue(r, depth + 1);
        const off = r.u32();
        const len = r.u32();
        out = new G[TYPED[kind] || 'Uint8Array'](buf, off, len);
        break;
      }
      case 0x16: { const buf = readValue(r, depth + 1); const off = r.u32(); const len = r.u32(); out = new DataView(buf, off, len); break; }
      case 0x17: {
        out = new Map();
        r.memory[id] = out;
        const n = r.u32();
        for (let i = 0; i < n; i++) { const k = readValue(r, depth + 1); out.set(k, readValue(r, depth + 1)); }
        return out;
      }
      case 0x18: {
        out = new Set();
        r.memory[id] = out;
        const n = r.u32();
        for (let i = 0; i < n; i++) out.add(readValue(r, depth + 1));
        return out;
      }
      case 0x19: out = Object(r.u8() !== 0); break;
      case 0x1A: out = Object(r.f64()); break;
      case 0x1B: out = Object(r.str()); break;
      case 0x1C: {
        const name = r.str();
        const msg = r.str();
        const C = { EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError }[name] || Error;
        out = new C(msg);
        break;
      }
      case 0x1D: {
        const type = r.str();
        const b = r.bytes();
        out = typeof G.Blob === 'function' ? new G.Blob([b], { type }) : b.buffer;
        break;
      }
      case 0x1E: {
        const name = r.str();
        const type = r.str();
        const lastModified = r.f64();
        const b = r.bytes();
        out = typeof G.File === 'function' ? new G.File([b], name, { type, lastModified }) : b.buffer;
        break;
      }
      case 0x1F: out = Object(BigInt(r.str())); break;
      case 0x20: { const msg = r.str(); const name = r.str(); out = new DOMException(msg, name); break; }
      case 0x21: case 0x22: {
        const cw = r.u32(); const ch = r.u32();
        const cs = t === 0x21 ? r.str() : null;
        const b = r.bytes();
        void G.ImageData;
        out = t === 0x21 ? G.__rustomiumCanvasClone.deserialize('imgdata', [cw, ch, cs, b.buffer])
          : G.__rustomiumCanvasClone.deserialize('imgbmp', [cw, ch, b.buffer]);
        break;
      }
      case 0x23: {
        const n = r.u32();
        const items = [];
        r.memory[id] = undefined;
        for (let i = 0; i < n; i++) items.push(readValue(r, depth + 1));
        const fileList = G.__rustomiumFileList;
        out = fileList ? fileList.make(items) : items;
        break;
      }
      case 0x24: {
        const sealed = N.sealedFromBytes(r.bytes().buffer);
        if (!sealed || !G.__rustomiumCryptoClone) throw fail('DataCloneError', 'Invalid serialized data.');
        out = G.__rustomiumCryptoClone.deserialize(sealed);
        break;
      }
      case 0x26: {
        const name = r.str();
        const numbers = [];
        for (let n = Math.min(r.u32(), 16); n > 0; n--) numbers.push(r.f64());
        out = N.shared.geometry.deserialize(name, numbers);
        if (!out) throw fail('DataCloneError', 'Invalid serialized data.');
        break;
      }
      case 0x25: {
        const text = r.str();
        void G.FileSystemHandle; // Loads fs.js.
        if (!G.__rustomiumFsClone) throw fail('DataCloneError', 'Invalid serialized data.');
        out = G.__rustomiumFsClone.deserialize(text);
        break;
      }
      default: throw fail('DataCloneError', 'Invalid serialized data.');
    }
    r.memory[id] = out;
    return out;
  }

  // ============================================================ keys

  // Keys are kept encoded (rustomium_storage::idb::key) as "byte strings"
  // (one char per byte), which compare like the bytes.
  const f64buf = new DataView(new ArrayBuffer(8));
  function encodeNumber(v) {
    if (v === 0) v = 0;
    f64buf.setFloat64(0, v);
    let s = '';
    const neg = f64buf.getUint8(0) & 0x80;
    for (let i = 0; i < 8; i++) {
      let b = f64buf.getUint8(i);
      if (neg) b = ~b & 0xff;
      else if (i === 0) b |= 0x80;
      s += String.fromCharCode(b);
    }
    return s;
  }
  function decodeNumber(s, at) {
    const neg = !(s.charCodeAt(at) & 0x80);
    for (let i = 0; i < 8; i++) {
      let b = s.charCodeAt(at + i);
      if (neg) b = ~b & 0xff;
      else if (i === 0) b &= 0x7f;
      f64buf.setUint8(i, b);
    }
    return f64buf.getFloat64(0);
  }
  const INVALID = {};
  // https://w3c.github.io/IndexedDB/#convert-a-value-to-a-key → encoded key or INVALID.
  function toKey(input, seen) {
    const t = typeof input;
    if (t === 'number') return Number.isNaN(input) ? INVALID : '\x10' + encodeNumber(input);
    if (t === 'string') {
      let s = '\x30';
      for (let i = 0; i < input.length; i++) {
        const c = input.charCodeAt(i);
        s += '\x01' + String.fromCharCode(c >> 8, c & 0xff);
      }
      return s + '\x00';
    }
    if (input === null || t !== 'object') return INVALID;
    const kind = toStr.call(input);
    if (kind === '[object Date]') {
      const ms = Date.prototype.getTime.call(input);
      return Number.isNaN(ms) ? INVALID : '\x20' + encodeNumber(ms);
    }
    let bytes = null;
    if (kind === '[object ArrayBuffer]') {
      if (abDetached && abDetached.call(input)) return INVALID;
      bytes = new Uint8Array(abSlice.call(input, 0));
    } else if (ArrayBuffer.isView(input)) {
      if (abDetached && abDetached.call(input.buffer)) return INVALID;
      bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    }
    if (bytes) {
      let s = '\x40';
      for (let i = 0; i < bytes.length; i++) s += '\x01' + String.fromCharCode(bytes[i]);
      return s + '\x00';
    }
    if (Array.isArray(input)) {
      seen = seen || [];
      if (seen.includes(input)) return INVALID;
      seen.push(input);
      const len = input.length;
      let s = '\x50';
      for (let i = 0; i < len; i++) {
        if (!hasOwn(input, i)) return INVALID;
        const k = toKey(input[i], seen);
        if (k === INVALID) return INVALID;
        s += k;
      }
      seen.pop();
      return s + '\x00';
    }
    return INVALID;
  }
  // Decodes an encoded key into a JS value; returns [value, next position].
  function decodeKeyAt(s, p) {
    const t = s.charCodeAt(p);
    if (t === 0x10) return [decodeNumber(s, p + 1), p + 9];
    if (t === 0x20) return [new Date(decodeNumber(s, p + 1)), p + 9];
    if (t === 0x30) {
      let i = p + 1;
      const units = [];
      let out = '';
      while (s.charCodeAt(i) === 1) {
        units.push((s.charCodeAt(i + 1) << 8) | s.charCodeAt(i + 2));
        i += 3;
        if (units.length >= 4096) { out += String.fromCharCode.apply(null, units); units.length = 0; }
      }
      out += String.fromCharCode.apply(null, units);
      return [out, i + 1];
    }
    if (t === 0x40) {
      let i = p + 1;
      const bytes = [];
      while (s.charCodeAt(i) === 1) { bytes.push(s.charCodeAt(i + 1)); i += 2; }
      return [new Uint8Array(bytes).buffer, i + 1];
    }
    if (t === 0x50) {
      let i = p + 1;
      const arr = [];
      while (i < s.length && s.charCodeAt(i) !== 0) {
        const [v, n] = decodeKeyAt(s, i);
        arr.push(v);
        i = n;
      }
      return [arr, i + 1];
    }
    throw fail('DataError', 'Invalid key.');
  }
  const decodeKey = (s) => decodeKeyAt(s, 0)[0];
  const keyToBuffer = (s) => {
    const b = new Uint8Array(s.length);
    for (let i = 0; i < s.length; i++) b[i] = s.charCodeAt(i);
    return b.buffer;
  };
  const bufferToKey = (buf) => {
    const b = new Uint8Array(buf);
    let s = '';
    for (let i = 0; i < b.length; i += 4096) s += String.fromCharCode.apply(null, b.subarray(i, i + 4096));
    return s;
  };
  const cmpKeys = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
  function keyOrThrow(v) {
    const k = toKey(v);
    if (k === INVALID) throw fail('DataError', 'The parameter is not a valid key.');
    return k;
  }

  // https://w3c.github.io/IndexedDB/#valid-key-path
  const IDENT = /^[$_\p{ID_Start}][$‌‍\p{ID_Continue}]*$/u;
  const validPathString = (p) => p === '' || p.split('.').every((s) => IDENT.test(s));
  function validKeyPath(kp) {
    if (typeof kp === 'string') return validPathString(kp);
    if (Array.isArray(kp)) return kp.length > 0 && kp.every((p) => typeof p === 'string' && validPathString(p));
    return false;
  }
  function normalizeKeyPath(kp) {
    if (kp === null || kp === undefined) return null;
    if (Array.isArray(kp)) return kp.map(String);
    if (typeof kp === 'object' && typeof kp[Symbol.iterator] === 'function' && typeof kp !== 'string') return Array.from(kp, String);
    return String(kp);
  }
  // https://w3c.github.io/IndexedDB/#evaluate-a-key-path-on-a-value → value or INVALID.
  function evaluatePath(value, path) {
    if (Array.isArray(path)) {
      const out = [];
      for (const p of path) {
        const v = evaluatePath(value, p);
        if (v === INVALID) return INVALID;
        out.push(v);
      }
      return out;
    }
    if (path === '') return value;
    for (const id of path.split('.')) {
      if (typeof value === 'string' && id === 'length') value = value.length;
      else if (Array.isArray(value) && id === 'length') value = value.length;
      else if (isBlob(value) && (id === 'size' || id === 'type')) value = value[id];
      else if (isFile(value) && (id === 'name' || id === 'lastModified')) value = value[id];
      else {
        if (value === null || typeof value !== 'object') return INVALID;
        if (!hasOwn(value, id)) return INVALID;
        value = value[id];
      }
    }
    return value;
  }
  function couldInject(value, path) {
    const ids = path.split('.');
    ids.pop();
    for (const id of ids) {
      if (value === null || typeof value !== 'object') return false;
      if (!hasOwn(value, id)) return true;
      value = value[id];
    }
    return value !== null && typeof value === 'object';
  }
  function inject(value, path, key) {
    const ids = path.split('.');
    const last = ids.pop();
    for (const id of ids) {
      if (value === null || typeof value !== 'object') return;
      if (!hasOwn(value, id)) Object.defineProperty(value, id, { value: {}, writable: true, enumerable: true, configurable: true });
      value = value[id];
    }
    if (value !== null && typeof value === 'object') {
      Object.defineProperty(value, last, { value: key, writable: true, enumerable: true, configurable: true });
    }
  }

  // ============================================================ IDBKeyRange

  class IDBKeyRange {
    constructor() { illegal(); }
    get lower() { const s = st(this, 'range'); return s.lower === null ? undefined : decodeKey(s.lower); }
    get upper() { const s = st(this, 'range'); return s.upper === null ? undefined : decodeKey(s.upper); }
    get lowerOpen() { return st(this, 'range').lowerOpen; }
    get upperOpen() { return st(this, 'range').upperOpen; }
    includes(key) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'includes' on 'IDBKeyRange': 1 argument required, but only 0 present.");
      const s = st(this, 'range');
      return inRange(s, keyOrThrow(key));
    }
    static only(value) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'only' on 'IDBKeyRange': 1 argument required, but only 0 present.");
      const k = keyOrThrow(value);
      return makeRange(k, k, false, false);
    }
    static lowerBound(lower, open = false) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'lowerBound' on 'IDBKeyRange': 1 argument required, but only 0 present.");
      return makeRange(keyOrThrow(lower), null, !!open, true);
    }
    static upperBound(upper, open = false) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'upperBound' on 'IDBKeyRange': 1 argument required, but only 0 present.");
      return makeRange(null, keyOrThrow(upper), true, !!open);
    }
    static bound(lower, upper, lowerOpen = false, upperOpen = false) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'bound' on 'IDBKeyRange': 2 arguments required, but only ${arguments.length} present.`);
      const l = keyOrThrow(lower);
      const u = keyOrThrow(upper);
      if (l > u || (l === u && (lowerOpen || upperOpen))) throw fail('DataError', 'The lower key is greater than the upper key.');
      return makeRange(l, u, !!lowerOpen, !!upperOpen);
    }
  }
  tag(IDBKeyRange, 'IDBKeyRange');
  global('IDBKeyRange', IDBKeyRange);
  function makeRange(lower, upper, lowerOpen, upperOpen) {
    const r = Object.create(IDBKeyRange.prototype);
    S.set(r, { kind: 'range', lower, upper, lowerOpen, upperOpen });
    return r;
  }
  function inRange(r, k) {
    if (r.lower !== null && (k < r.lower || (r.lowerOpen && k === r.lower))) return false;
    if (r.upper !== null && (k > r.upper || (r.upperOpen && k === r.upper))) return false;
    return true;
  }
  // https://w3c.github.io/IndexedDB/#convert-a-value-to-a-key-range
  function toRange(value, nullDisallowed) {
    const s = S.get(value);
    if (s && s.kind === 'range') return s;
    if (value === undefined || value === null) {
      if (nullDisallowed) throw fail('DataError', 'The parameter is not a valid key or key range.');
      return { kind: 'range', lower: null, upper: null, lowerOpen: false, upperOpen: false };
    }
    const k = toKey(value);
    if (k === INVALID) throw fail('DataError', 'The parameter is not a valid key or key range.');
    return { kind: 'range', lower: k, upper: k, lowerOpen: false, upperOpen: false };
  }
  const rangeArg = (r) => (r.lower === null && r.upper === null ? null :
    [r.lower === null ? null : keyToBuffer(r.lower), r.upper === null ? null : keyToBuffer(r.upper), r.lowerOpen, r.upperOpen]);

  // ============================================================ DOMStringList

  class DOMStringList {
    constructor() { illegal(); }
    get length() { return st(this, 'list').items.length; }
    item(i) {
      const items = st(this, 'list').items;
      const n = Number(i) >>> 0;
      return n < items.length ? items[n] : null;
    }
    contains(s) { return st(this, 'list').items.includes(String(s)); }
    [Symbol.iterator]() { return st(this, 'list').items[Symbol.iterator](); }
  }
  tag(DOMStringList, 'DOMStringList');
  if (typeof G.DOMStringList !== 'function') global('DOMStringList', DOMStringList);
  const ListProto = (typeof G.DOMStringList === 'function' ? G.DOMStringList : DOMStringList).prototype;
  function stringList(items) {
    const sorted = items.slice().sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    const l = Object.create(DOMStringList.prototype);
    void ListProto;
    S.set(l, { kind: 'list', items: sorted });
    sorted.forEach((s, i) => Object.defineProperty(l, i, { value: s, enumerable: true }));
    return l;
  }

  // ============================================================ events

  const VCE = new WeakMap();
  class IDBVersionChangeEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'IDBVersionChangeEvent': 1 argument required, but only 0 present.");
      init = init === undefined || init === null ? {} : init;
      super(type, init);
      VCE.set(this, {
        oldVersion: init.oldVersion === undefined ? 0 : enforceRange(init.oldVersion, 'oldVersion'),
        newVersion: init.newVersion === undefined || init.newVersion === null ? null : enforceRange(init.newVersion, 'newVersion'),
      });
    }
    get oldVersion() { return VCE.get(this).oldVersion; }
    get newVersion() { return VCE.get(this).newVersion; }
  }
  tag(IDBVersionChangeEvent, 'IDBVersionChangeEvent');
  global('IDBVersionChangeEvent', IDBVersionChangeEvent);

  // Dispatches `event` at `target` and then (bubbling) at each of
  // `parents` (a request's transaction and database), keeping `target`.
  // Returns whether a listener threw.
  function dispatchWithParents(target, event, parents) {
    let threw = false;
    const onError = () => { threw = true; };
    G.addEventListener('error', onError, true);
    let stopped = false;
    const stop = event.stopPropagation;
    const stopNow = event.stopImmediatePropagation;
    Object.defineProperty(event, 'stopPropagation', { value: function () { stopped = true; return stop.call(this); }, configurable: true });
    Object.defineProperty(event, 'stopImmediatePropagation', { value: function () { stopped = true; return stopNow.call(this); }, configurable: true });
    const cb = Object.getOwnPropertyDescriptor(Event.prototype, 'cancelBubble');
    if (cb && cb.get && cb.set) {
      Object.defineProperty(event, 'cancelBubble', {
        get() { return stopped || cb.get.call(this); },
        set(v) { if (v) stopped = true; cb.set.call(this, v); },
        configurable: true,
      });
    }
    try {
      target.dispatchEvent(event);
      if (event.bubbles) {
        Object.defineProperty(event, 'target', { value: target, configurable: true });
        Object.defineProperty(event, 'srcElement', { value: target, configurable: true });
        for (const p of parents) {
          if (stopped || !p) break;
          p.dispatchEvent(event);
        }
      }
    } finally {
      G.removeEventListener('error', onError, true);
    }
    return threw;
  }
  const simpleEvent = (type, bubbles, cancelable) => new Event(type, { bubbles, cancelable });

  // ============================================================ IDBRequest

  // A trusted EventTarget base whose subclasses get on<event> handlers.
  function handlers(proto, names) {
    for (const n of names) {
      const key = 'on' + n;
      const slot = new WeakMap();
      getter(proto, key, function () { return slot.has(this) ? slot.get(this).f : null; }, function (f) {
        const old = slot.get(this);
        if (old) this.removeEventListener(n, old.l);
        if (typeof f === 'function' || (f !== null && typeof f === 'object')) {
          const l = function (e) { return typeof f === 'function' ? f.call(this, e) : undefined; };
          slot.set(this, { f, l });
          this.addEventListener(n, l);
        } else slot.delete(this);
      });
    }
  }

  class IDBRequest extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
    get result() {
      const s = st(this);
      if (s.readyState !== 'done') throw fail('InvalidStateError', 'The request has not finished.');
      return s.result;
    }
    get error() {
      const s = st(this);
      if (s.readyState !== 'done') throw fail('InvalidStateError', 'The request has not finished.');
      return s.error;
    }
    get source() { return st(this).source; }
    get transaction() { return st(this).transaction; }
    get readyState() { return st(this).readyState; }
  }
  handlers(IDBRequest.prototype, ['success', 'error']);
  tag(IDBRequest, 'IDBRequest');
  global('IDBRequest', IDBRequest);

  class IDBOpenDBRequest extends IDBRequest {
    constructor(token) { super(token); }
  }
  handlers(IDBOpenDBRequest.prototype, ['blocked', 'upgradeneeded']);
  tag(IDBOpenDBRequest, 'IDBOpenDBRequest');
  global('IDBOpenDBRequest', IDBOpenDBRequest);

  function newRequest(Cls, source, txn) {
    const r = new Cls(TOKEN);
    S.set(r, { kind: 'request', readyState: 'pending', result: undefined, error: null, source, transaction: txn });
    return r;
  }

  // ============================================================ IDBFactory

  const openRequests = new Map();
  const connections = new Map();
  const transactions = new Map();

  function factoryOrigin(what) {
    const origin = N.origin();
    if (origin === 'null' || !N.available()) throw fail('SecurityError', `Failed to execute '${what}' on 'IDBFactory': access to the Indexed Database API is denied in this context.`);
    return origin;
  }

  class IDBFactory {
    constructor() { illegal(); }
    open(name, version) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'open' on 'IDBFactory': 1 argument required, but only 0 present.");
      st(this, 'factory');
      name = String(name);
      if (version !== undefined) {
        version = enforceRange(version, "The 'version' argument");
        if (version === 0) throw new TypeError("Failed to execute 'open' on 'IDBFactory': The version provided must not be 0.");
      }
      const origin = factoryOrigin('open');
      const req = newRequest(IDBOpenDBRequest, null, null);
      const id = N.nextId();
      openRequests.set(id, { req, name, origin });
      N.idb('open', id, origin, name, version === undefined ? null : version);
      return req;
    }
    deleteDatabase(name) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'deleteDatabase' on 'IDBFactory': 1 argument required, but only 0 present.");
      st(this, 'factory');
      name = String(name);
      const origin = factoryOrigin('deleteDatabase');
      const req = newRequest(IDBOpenDBRequest, null, null);
      const id = N.nextId();
      openRequests.set(id, { req, name, origin, deleting: true });
      N.idb('deleteDatabase', id, origin, name);
      return req;
    }
    databases() {
      try {
        st(this, 'factory');
        const origin = factoryOrigin('databases');
        const list = unwrap(N.query('databases', origin));
        return Promise.resolve(list.map(([name, version]) => ({ name, version })));
      } catch (e) {
        return Promise.reject(e);
      }
    }
    cmp(first, second) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'cmp' on 'IDBFactory': 2 arguments required, but only ${arguments.length} present.`);
      return cmpKeys(keyOrThrow(first), keyOrThrow(second));
    }
  }
  tag(IDBFactory, 'IDBFactory');
  global('IDBFactory', IDBFactory);
  const factory = Object.create(IDBFactory.prototype);
  S.set(factory, { kind: 'factory' });
  def(G, 'indexedDB', { get: function indexedDB() { return factory; } });

  // ============================================================ IDBDatabase

  class IDBDatabase extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
    get name() { return st(this, 'db').name; }
    get version() { return st(this, 'db').version; }
    get objectStoreNames() {
      const s = st(this, 'db');
      return stringList([...s.schema.keys()]);
    }
    transaction(storeNames, mode = 'readonly', options = undefined) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'transaction' on 'IDBDatabase': 1 argument required, but only 0 present.");
      const s = st(this, 'db');
      mode = String(mode);
      if (!['readonly', 'readwrite', 'versionchange'].includes(mode)) throw new TypeError(`The provided value '${mode}' is not a valid enum value of type IDBTransactionMode.`);
      if (options !== undefined && options !== null && options.durability !== undefined &&
        !['default', 'strict', 'relaxed'].includes(String(options.durability))) {
        throw new TypeError(`The provided value '${options.durability}' is not a valid enum value of type IDBTransactionDurability.`);
      }
      if (s.upgrade && s.upgrade.state !== 'finished') throw fail('InvalidStateError', 'A version change transaction is running.');
      if (s.closePending) throw fail('InvalidStateError', 'The database connection is closing.');
      let names;
      if (typeof storeNames === 'string') names = [storeNames];
      else if (storeNames !== null && typeof storeNames === 'object' && typeof storeNames[Symbol.iterator] === 'function') names = Array.from(storeNames, String);
      else names = [String(storeNames)];
      names = [...new Set(names)].sort();
      for (const n of names) if (!s.schema.has(n)) throw fail('NotFoundError', `One of the specified object stores ('${n}') was not found.`);
      if (names.length === 0) throw fail('InvalidAccessError', 'The storeNames parameter was empty.');
      if (mode === 'versionchange') throw new TypeError("The 'versionchange' mode cannot be used here.");
      const durability = options && options.durability !== undefined ? String(options.durability) : 'default';
      return newTransaction(this, names, mode, durability);
    }
    close() {
      const s = st(this, 'db');
      closeConnection(s);
    }
    createObjectStore(name, options) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createObjectStore' on 'IDBDatabase': 1 argument required, but only 0 present.");
      const s = st(this, 'db');
      name = String(name);
      options = options === undefined || options === null ? {} : options;
      const keyPathIn = options.keyPath === undefined ? null : options.keyPath;
      const autoIncrement = !!options.autoIncrement;
      const t = s.upgrade;
      if (!t || t.state === 'finished') throw fail('InvalidStateError', 'The database is not running a version change transaction.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      const keyPath = normalizeKeyPath(keyPathIn);
      if (keyPath !== null && !validKeyPath(keyPath)) throw fail('SyntaxError', 'The keyPath option is not a valid key path.');
      if (s.schema.has(name)) throw fail('ConstraintError', `An object store with the specified name ('${name}') already exists.`);
      if (autoIncrement && (keyPath === '' || Array.isArray(keyPath))) throw fail('InvalidAccessError', 'The autoIncrement option is set and the keyPath option is empty or an array.');
      const meta = { name, keyPath, autoIncrement, indexes: new Map(), deleted: false };
      s.schema.set(name, meta);
      post(t, null, 'createStore', name, keyPath === null ? null : jsonPath(keyPath), autoIncrement);
      t.scope = [...s.schema.keys()].sort();
      return storeHandle(t, meta);
    }
    deleteObjectStore(name) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'deleteObjectStore' on 'IDBDatabase': 1 argument required, but only 0 present.");
      const s = st(this, 'db');
      name = String(name);
      const t = s.upgrade;
      if (!t || t.state === 'finished') throw fail('InvalidStateError', 'The database is not running a version change transaction.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      const meta = s.schema.get(name);
      if (!meta) throw fail('NotFoundError', `The specified object store ('${name}') was not found.`);
      s.schema.delete(name);
      meta.deleted = true;
      for (const ix of meta.indexes.values()) ix.deleted = true;
      meta.indexes = new Map();
      t.stores.delete(name);
      t.scope = [...s.schema.keys()].sort();
      post(t, null, 'deleteStore', name);
    }
  }
  handlers(IDBDatabase.prototype, ['abort', 'close', 'error', 'versionchange']);
  tag(IDBDatabase, 'IDBDatabase');
  global('IDBDatabase', IDBDatabase);
  const jsonPath = (kp) => JSON.stringify(Array.isArray(kp) ? { Array: kp } : { String: kp });

  function newConnection(conn, name, version, stores, origin) {
    const db = new IDBDatabase(TOKEN);
    const schema = new Map();
    for (const s of stores) {
      const indexes = new Map();
      for (const ix of s.indexes) {
        indexes.set(ix.name, {
          name: ix.name,
          keyPath: ix.key_path.String !== undefined ? ix.key_path.String : ix.key_path.Array,
          unique: ix.unique,
          multiEntry: ix.multi_entry,
          deleted: false,
        });
      }
      schema.set(s.name, {
        name: s.name,
        keyPath: s.key_path === null ? null : s.key_path.String !== undefined ? s.key_path.String : s.key_path.Array,
        autoIncrement: s.auto_increment,
        indexes,
        deleted: false,
      });
    }
    const s = { kind: 'db', db, conn, name, version, schema, origin, closePending: false, upgrade: null, txns: new Set() };
    S.set(db, s);
    connections.set(conn, s);
    return s;
  }

  function closeConnection(s, forced) {
    if (s.closePending) return;
    s.closePending = true;
    N.idb('close', s.conn);
    if (forced) {
      for (const t of [...s.txns]) if (t.state !== 'finished') abortTransaction(t, fail('AbortError', 'The connection was closed.'));
      queueTask(() => s.db.dispatchEvent(simpleEvent('close', false, false)));
    }
  }

  // ============================================================ IDBTransaction

  class IDBTransaction extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
    get objectStoreNames() {
      const t = st(this, 'txn');
      return stringList(t.mode === 'versionchange' ? [...t.dbs.schema.keys()] : t.scope);
    }
    get mode() { return st(this, 'txn').mode; }
    get durability() { return st(this, 'txn').durability; }
    get db() { return st(this, 'txn').db; }
    get error() { return st(this, 'txn').error; }
    objectStore(name) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'objectStore' on 'IDBTransaction': 1 argument required, but only 0 present.");
      const t = st(this, 'txn');
      name = String(name);
      if (t.state === 'finished') throw fail('InvalidStateError', 'The transaction has finished.');
      const meta = t.dbs.schema.get(name);
      if (!meta || (t.mode !== 'versionchange' && !t.scope.includes(name))) throw fail('NotFoundError', `The specified object store ('${name}') was not found.`);
      return storeHandle(t, meta);
    }
    commit() {
      const t = st(this, 'txn');
      if (t.state !== 'active') throw fail('InvalidStateError', 'The transaction is not active.');
      t.explicitCommit = true;
      t.state = 'inactive';
      maybeCommit(t);
    }
    abort() {
      const t = st(this, 'txn');
      if (t.state === 'committing' || t.state === 'finished') throw fail('InvalidStateError', 'The transaction has finished.');
      abortTransaction(t, null);
    }
  }
  handlers(IDBTransaction.prototype, ['abort', 'complete', 'error']);
  tag(IDBTransaction, 'IDBTransaction');
  global('IDBTransaction', IDBTransaction);

  function makeTransaction(dbs, id, scope, mode, durability) {
    const txn = new IDBTransaction(TOKEN);
    const t = {
      kind: 'txn', txn, id, dbs, db: dbs.db, scope, mode, durability, state: 'active', error: null,
      pending: [], stores: new Map(), outbox: [], holds: 0, commitWanted: false, explicitCommit: false,
    };
    S.set(txn, t);
    transactions.set(id, t);
    dbs.txns.add(t);
    return t;
  }

  function newTransaction(db, scope, mode, durability) {
    const dbs = st(db, 'db');
    const id = N.nextId();
    const t = makeTransaction(dbs, id, scope, mode, durability);
    N.idb('begin', dbs.conn, id, JSON.stringify(scope), mode === 'readwrite');
    // Inactive once the creating task ends.
    queueTask(() => {
      if (t.state === 'active') t.state = 'inactive';
      maybeCommit(t);
    });
    return t.txn;
  }

  // Sends an operation (queued while blob values are being read).
  function post(t, req, kind, ...args) {
    const id = req ? req.id : N.nextId();
    if (!req) t.pending.push({ id, internal: true, kind });
    const send = () => N.op(t.id, id, kind, ...args);
    if (t.holds > 0 || t.outbox.length) t.outbox.push(send);
    else send();
  }
  function flushOutbox(t) {
    while (t.holds === 0 && t.outbox.length) t.outbox.shift()();
    if (t.holds === 0) maybeCommit(t);
  }

  // Creates a request in `t` and posts its operation.
  function request(t, source, kind, decode, ...args) {
    const r = newRequest(IDBRequest, source, t.txn);
    const entry = { id: N.nextId(), req: r, decode, kind };
    t.pending.push(entry);
    post(t, entry, kind, ...args);
    return r;
  }

  // Auto-commit: an inactive transaction without pending requests commits
  // (schema operations still queued in the service run first).
  function maybeCommit(t) {
    if (t.state !== 'inactive' || t.holds > 0 || t.outbox.length) return;
    if (!t.explicitCommit && t.pending.some((p) => !p.internal)) return;
    t.state = 'committing';
    N.idb('commit', t.id);
  }

  function abortTransaction(t, error) {
    if (t.state === 'finished') return;
    const wasUpgrade = t.mode === 'versionchange';
    t.state = 'finished';
    t.error = error;
    N.idb('abort', t.id);
    const pending = t.pending;
    t.pending = [];
    t.outbox = [];
    for (const p of pending) {
      if (p.internal || !p.req) continue;
      const rs = S.get(p.req);
      rs.readyState = 'done';
      rs.result = undefined;
      rs.error = fail('AbortError', 'The transaction was aborted, so the request cannot be fulfilled.');
      queueTask(() => {
        dispatchWithParents(p.req, simpleEvent('error', true, true), [t.txn, t.db]);
      });
    }
    if (wasUpgrade) revertUpgrade(t);
    queueTask(() => {
      dispatchWithParents(t.txn, simpleEvent('abort', true, false), [t.db]);
      finishTransaction(t);
      if (wasUpgrade) upgradeFailed(t);
    });
  }

  function finishTransaction(t) {
    transactions.delete(t.id);
    t.dbs.txns.delete(t);
    if (t.dbs.upgrade === t) t.dbs.upgrade = null;
  }

  // ============================================================ results

  function deliver(t, reqId, result) {
    if (t.state === 'finished') return;
    const i = t.pending.findIndex((p) => p.id === reqId);
    if (i < 0) return;
    const entry = t.pending[i];
    t.pending.splice(i, 1);
    const [type, value] = result;
    if (entry.internal) {
      if (type === 'error') {
        // A schema operation failed (e.g. a unique index over existing
        // records): the transaction aborts with that error.
        abortTransaction(t, fail(value[0], value[1]));
        return;
      }
      if (t.state === 'inactive') maybeCommit(t);
      return;
    }
    const r = entry.req;
    const rs = S.get(r);
    rs.readyState = 'done';
    let event;
    if (type === 'error') {
      rs.result = undefined;
      rs.error = fail(value[0], value[1]);
      event = simpleEvent('error', true, true);
    } else {
      try {
        rs.result = entry.decode ? entry.decode(type, value) : undefined;
        rs.error = null;
      } catch (e) {
        rs.result = undefined;
        rs.error = e instanceof DOMException ? e : fail('DataError', String(e));
      }
      event = simpleEvent('success', false, false);
    }
    if (t.state === 'inactive') t.state = 'active';
    const threw = dispatchWithParents(r, event, [t.txn, t.db]);
    N.microtasks();
    if (t.state === 'active') t.state = 'inactive';
    if (t.state === 'finished') return;
    if (threw) {
      abortTransaction(t, fail('AbortError', 'An event listener threw an exception.'));
      return;
    }
    if (event.type === 'error' && !event.defaultPrevented) {
      abortTransaction(t, rs.error);
      return;
    }
    maybeCommit(t);
  }

  function txnDone(t, error) {
    if (t.state === 'finished') return;
    if (error) {
      abortTransaction(t, fail(error[0], error[1]));
      return;
    }
    t.state = 'finished';
    finishTransaction(t);
    t.txn.dispatchEvent(simpleEvent('complete', false, false));
    if (t.mode === 'versionchange') upgradeDone(t);
  }

  // ============================================================ upgrades

  function revertUpgrade(t) {
    const dbs = t.dbs;
    dbs.version = t.oldVersion;
    // Stores and indexes created in the upgrade disappear; deleted ones
    // come back (with their old names).
    for (const [name, meta] of dbs.schema) if (!t.snapshot.has(meta)) { meta.deleted = true; for (const ix of meta.indexes.values()) ix.deleted = true; dbs.schema.delete(name); }
    dbs.schema = new Map();
    for (const [meta, saved] of t.snapshot) {
      meta.name = saved.name;
      meta.deleted = false;
      meta.indexes = new Map(saved.indexes.map((ix) => [ix.name, ix]));
      for (const ix of saved.indexes) { ix.name = ix.savedName; ix.deleted = false; }
      dbs.schema.set(meta.name, meta);
    }
    for (const h of t.handles || []) {
      const hs = S.get(h);
      if (hs && hs.meta.deleted) hs.deleted = true;
    }
    dbs.closePending = true;
    N.idb('close', dbs.conn);
  }

  function upgradeDone(t) {
    const o = t.openRequest;
    if (!o) return;
    const rs = S.get(o.req);
    rs.transaction = null;
    if (t.dbs.closePending) {
      rs.result = undefined;
      rs.error = fail('AbortError', 'The connection was closed before the upgrade finished.');
      o.req.dispatchEvent(simpleEvent('error', true, true));
      return;
    }
    o.req.dispatchEvent(simpleEvent('success', false, false));
  }

  function upgradeFailed(t) {
    const o = t.openRequest;
    if (!o) return;
    const rs = S.get(o.req);
    rs.transaction = null;
    rs.result = undefined;
    rs.error = fail('AbortError', 'The version change transaction was aborted.');
    o.req.dispatchEvent(simpleEvent('error', true, true));
  }

  // ============================================================ IDBObjectStore

  function storeHandle(t, meta) {
    let h = t.stores.get(meta.name);
    if (h && S.get(h).meta === meta) return h;
    h = Object.create(IDBObjectStore.prototype);
    S.set(h, { kind: 'store', t, meta, deleted: false, indexes: new Map() });
    t.stores.set(meta.name, h);
    (t.handles || (t.handles = [])).push(h);
    return h;
  }

  function checkStore(h, write) {
    const s = st(h, 'store');
    if (s.deleted || s.meta.deleted) throw fail('InvalidStateError', 'The object store has been deleted.');
    if (s.t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
    if (write && s.t.mode === 'readonly') throw fail('ReadOnlyError', 'The transaction is read-only.');
    return s;
  }

  // Decoders of results.
  const valueOf = (meta) => (type, v) => {
    if (type === 'item') return v === undefined ? undefined : readRecord(meta, v);
    return undefined;
  };
  function readRecord(meta, pair) {
    // `pair` is [primary key buffer, value buffer].
    const value = deserialize(pair[1]);
    if (meta.autoIncrement && typeof meta.keyPath === 'string' && meta.keyPath !== '') {
      if (evaluatePath(value, meta.keyPath) === INVALID) inject(value, meta.keyPath, decodeKey(bufferToKey(pair[0])));
    }
    return value;
  }
  const keyOfResult = (type, v) => (type === 'key' || type === 'item' ? (v === undefined ? undefined : decodeKey(bufferToKey(v))) : undefined);
  const listOfValues = (meta) => (type, v) => v.map((pair) => readRecord(meta, pair));
  const listOfKeys = (type, v) => v.map((b) => decodeKey(bufferToKey(b)));
  const countOf = (type, v) => v;

  // https://w3c.github.io/IndexedDB/#idbrecord
  const REC = new WeakMap();
  class IDBRecord {
    constructor() { illegal(); }
    get key() { return REC.get(this).key; }
    get primaryKey() { return REC.get(this).primaryKey; }
    get value() { return REC.get(this).value; }
  }
  tag(IDBRecord, 'IDBRecord');
  global('IDBRecord', IDBRecord);
  const listOfRecords = (meta) => (type, v) => v.map((t) => {
    const r = Object.create(IDBRecord.prototype);
    REC.set(r, { key: decodeKey(bufferToKey(t[0])), primaryKey: decodeKey(bufferToKey(t[1])), value: readRecord(meta, [t[1], t[2]]) });
    return r;
  });
  // getAll(query, count) or getAll(IDBGetAllOptions) (and getAllKeys,
  // getAllRecords): https://w3c.github.io/IndexedDB/#dictdef-idbgetalloptions
  const isOptions = (q) => q !== null && typeof q === 'object' && !S.has(q) && toKey(q) === INVALID;
  function getAllRequest(ss, source, ix, query, count, kind) {
    let direction = 'next';
    if (isOptions(query)) {
      const o = query;
      query = o.query;
      count = o.count;
      if (o.direction !== undefined) {
        direction = String(o.direction);
        if (!DIRECTIONS.includes(direction)) throw new TypeError(`The provided value '${direction}' is not a valid enum value of type IDBCursorDirection.`);
      }
    }
    const r = toRange(query, false);
    const n = count === undefined ? 0 : enforceRange(count, 'count');
    const decode = kind === 'values' ? listOfValues(ss.meta) : kind === 'keys' ? listOfKeys : listOfRecords(ss.meta);
    return request(ss.t, source, 'getAll', decode, ss.meta.name, ix ? ix.name : null, rangeArg(r), n, kind === 'keys', direction, kind === 'records');
  }

  // Clones `value` for storage: returns { w, clone } (blob bytes later).
  function cloneForStore(t, value) {
    const prev = t.state;
    t.state = 'inactive';
    try {
      const w = serialize(value);
      const clone = deserializeLocal(w);
      return { w, clone };
    } finally {
      if (t.state === 'inactive') t.state = prev;
    }
  }
  // A clone for key path evaluation (blobs stand for themselves).
  function deserializeLocal(w) {
    if (!w.blobs.length) return deserialize(w.finish());
    const bytes = w.finish(new Map());
    return deserialize(bytes);
  }
  // Posts a put once blob bytes are known (later operations of the
  // transaction wait behind it, keeping their order).
  function postValue(t, entry, store, w, key, overwrite) {
    const keyBuf = key === null ? null : keyToBuffer(key);
    if (!w.blobs.length) {
      post(t, entry, 'put', store, w.finish().buffer, keyBuf, overwrite);
      return;
    }
    const map = new Map();
    t.outbox.push(() => N.op(t.id, entry.id, 'put', store, w.finish(map).buffer, keyBuf, overwrite));
    t.holds++;
    const done = () => {
      t.holds--;
      flushOutbox(t);
    };
    Promise.all(w.blobs.map((b) => b.arrayBuffer().then((buf) => map.set(b, new Uint8Array(buf))))).then(done, done);
  }

  function putOrAdd(h, value, key, overwrite, what) {
    const s = checkStore(h, true);
    const meta = s.meta;
    const t = s.t;
    const inline = meta.keyPath !== null;
    if (inline && key !== undefined) throw fail('DataError', `Failed to execute '${what}' on 'IDBObjectStore': The object store uses in-line keys and the key parameter was provided.`);
    if (!inline && !meta.autoIncrement && key === undefined) throw fail('DataError', `Failed to execute '${what}' on 'IDBObjectStore': The object store uses out-of-line keys and has no key generator and the key parameter was not provided.`);
    let k = null;
    if (key !== undefined) k = keyOrThrow(key);
    const { w, clone } = cloneForStore(t, value);
    if (inline) {
      const kv = evaluatePath(clone, meta.keyPath);
      if (kv !== INVALID) {
        k = toKey(kv);
        if (k === INVALID) throw fail('DataError', `Failed to execute '${what}' on 'IDBObjectStore': Evaluating the object store's key path yielded a value that is not a valid key.`);
      } else if (!meta.autoIncrement) {
        throw fail('DataError', `Failed to execute '${what}' on 'IDBObjectStore': Evaluating the object store's key path did not yield a value.`);
      } else if (!couldInject(clone, meta.keyPath)) {
        throw fail('DataError', `Failed to execute '${what}' on 'IDBObjectStore': A generated key could not be inserted into the value.`);
      }
    }
    const r = newRequest(IDBRequest, h, t.txn);
    const entry = { id: N.nextId(), req: r, decode: keyOfResult, kind: 'put' };
    t.pending.push(entry);
    postValue(t, entry, meta.name, w, k, overwrite);
    return r;
  }

  class IDBObjectStore {
    constructor() { illegal(); }
    get name() { return st(this, 'store').meta.name; }
    set name(v) {
      const s = st(this, 'store');
      v = String(v);
      const t = s.t;
      if (t.mode !== 'versionchange') throw fail('InvalidStateError', 'The object store can only be renamed in a version change transaction.');
      if (s.deleted || s.meta.deleted) throw fail('InvalidStateError', 'The object store has been deleted.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      if (v === s.meta.name) return;
      if (t.dbs.schema.has(v)) throw fail('ConstraintError', `An object store with the specified name ('${v}') already exists.`);
      const old = s.meta.name;
      t.dbs.schema.delete(old);
      s.meta.name = v;
      t.dbs.schema.set(v, s.meta);
      t.stores.delete(old);
      t.stores.set(v, this);
      t.scope = [...t.dbs.schema.keys()].sort();
      post(t, null, 'renameStore', old, v);
    }
    get keyPath() {
      const kp = st(this, 'store').meta.keyPath;
      return Array.isArray(kp) ? kp.slice() : kp;
    }
    get indexNames() { return stringList([...st(this, 'store').meta.indexes.keys()]); }
    get transaction() { return st(this, 'store').t.txn; }
    get autoIncrement() { return st(this, 'store').meta.autoIncrement; }
    put(value, key) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'put' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      return putOrAdd(this, value, key, true, 'put');
    }
    add(value, key) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'add' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      return putOrAdd(this, value, key, false, 'add');
    }
    delete(query) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'delete' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      const s = checkStore(this, true);
      const r = toRange(query, true);
      return request(s.t, this, 'delete', () => undefined, s.meta.name, rangeArg(r));
    }
    clear() {
      const s = checkStore(this, true);
      return request(s.t, this, 'clear', () => undefined, s.meta.name);
    }
    get(query) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'get' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      const s = checkStore(this, false);
      const r = toRange(query, true);
      return request(s.t, this, 'get', valueOf(s.meta), s.meta.name, null, rangeArg(r), false);
    }
    getKey(query) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getKey' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      const s = checkStore(this, false);
      const r = toRange(query, true);
      return request(s.t, this, 'get', keyOfResult, s.meta.name, null, rangeArg(r), true);
    }
    getAll(query, count) {
      const s = checkStore(this, false);
      return getAllRequest(s, this, null, query, count, 'values');
    }
    getAllKeys(query, count) {
      const s = checkStore(this, false);
      return getAllRequest(s, this, null, query, count, 'keys');
    }
    getAllRecords(options) {
      const s = checkStore(this, false);
      return getAllRequest(s, this, null, options === undefined ? {} : options, undefined, 'records');
    }
    count(query) {
      const s = checkStore(this, false);
      const r = toRange(query, false);
      return request(s.t, this, 'count', countOf, s.meta.name, null, rangeArg(r));
    }
    openCursor(query, direction = 'next') {
      const s = checkStore(this, false);
      return openCursor(s, this, null, query, direction, false);
    }
    openKeyCursor(query, direction = 'next') {
      const s = checkStore(this, false);
      return openCursor(s, this, null, query, direction, true);
    }
    index(name) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'index' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      const s = st(this, 'store');
      name = String(name);
      if (s.deleted || s.meta.deleted) throw fail('InvalidStateError', 'The object store has been deleted.');
      if (s.t.state === 'finished') throw fail('InvalidStateError', 'The transaction has finished.');
      const ix = s.meta.indexes.get(name);
      if (!ix) throw fail('NotFoundError', `The specified index ('${name}') was not found.`);
      return indexHandle(this, ix);
    }
    createIndex(name, keyPath, options) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'createIndex' on 'IDBObjectStore': 2 arguments required, but only ${arguments.length} present.`);
      const s = st(this, 'store');
      name = String(name);
      options = options === undefined || options === null ? {} : options;
      const t = s.t;
      if (t.mode !== 'versionchange') throw fail('InvalidStateError', 'Indexes can only be created in a version change transaction.');
      if (s.deleted || s.meta.deleted) throw fail('InvalidStateError', 'The object store has been deleted.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      if (s.meta.indexes.has(name)) throw fail('ConstraintError', `An index with the specified name ('${name}') already exists.`);
      const kp = normalizeKeyPath(keyPath);
      if (kp === null || !validKeyPath(kp)) throw fail('SyntaxError', 'The keyPath argument is not a valid key path.');
      const unique = !!options.unique;
      const multiEntry = !!options.multiEntry;
      if (Array.isArray(kp) && multiEntry) throw fail('InvalidAccessError', 'The keyPath argument was an array and the multiEntry option is true.');
      const ix = { name, keyPath: kp, unique, multiEntry, deleted: false };
      s.meta.indexes.set(name, ix);
      post(t, null, 'createIndex', s.meta.name, name, jsonPath(kp), unique, multiEntry);
      return indexHandle(this, ix);
    }
    deleteIndex(name) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'deleteIndex' on 'IDBObjectStore': 1 argument required, but only 0 present.");
      const s = st(this, 'store');
      name = String(name);
      const t = s.t;
      if (t.mode !== 'versionchange') throw fail('InvalidStateError', 'Indexes can only be deleted in a version change transaction.');
      if (s.deleted || s.meta.deleted) throw fail('InvalidStateError', 'The object store has been deleted.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      const ix = s.meta.indexes.get(name);
      if (!ix) throw fail('NotFoundError', `The specified index ('${name}') was not found.`);
      s.meta.indexes.delete(name);
      ix.deleted = true;
      post(t, null, 'deleteIndex', s.meta.name, name);
    }
  }
  tag(IDBObjectStore, 'IDBObjectStore');
  global('IDBObjectStore', IDBObjectStore);

  // ============================================================ IDBIndex

  function indexHandle(storeH, ix) {
    const s = S.get(storeH);
    let h = s.indexes.get(ix);
    if (h) return h;
    h = Object.create(IDBIndex.prototype);
    S.set(h, { kind: 'index', store: storeH, ss: s, ix });
    s.indexes.set(ix, h);
    return h;
  }
  function checkIndex(h) {
    const s = st(h, 'index');
    if (s.ix.deleted || s.ss.deleted || s.ss.meta.deleted) throw fail('InvalidStateError', 'The index or its object store has been deleted.');
    if (s.ss.t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
    return s;
  }

  class IDBIndex {
    constructor() { illegal(); }
    get name() { return st(this, 'index').ix.name; }
    set name(v) {
      const s = st(this, 'index');
      v = String(v);
      const t = s.ss.t;
      if (t.mode !== 'versionchange') throw fail('InvalidStateError', 'The index can only be renamed in a version change transaction.');
      if (s.ix.deleted || s.ss.meta.deleted) throw fail('InvalidStateError', 'The index has been deleted.');
      if (t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
      if (v === s.ix.name) return;
      const indexes = s.ss.meta.indexes;
      if (indexes.has(v)) throw fail('ConstraintError', `An index with the specified name ('${v}') already exists.`);
      const old = s.ix.name;
      indexes.delete(old);
      s.ix.name = v;
      indexes.set(v, s.ix);
      post(t, null, 'renameIndex', s.ss.meta.name, old, v);
    }
    get objectStore() { return st(this, 'index').store; }
    get keyPath() { const kp = st(this, 'index').ix.keyPath; return Array.isArray(kp) ? kp.slice() : kp; }
    get multiEntry() { return st(this, 'index').ix.multiEntry; }
    get unique() { return st(this, 'index').ix.unique; }
    get(query) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'get' on 'IDBIndex': 1 argument required, but only 0 present.");
      const s = checkIndex(this);
      const r = toRange(query, true);
      return request(s.ss.t, this, 'get', valueOf(s.ss.meta), s.ss.meta.name, s.ix.name, rangeArg(r), false);
    }
    getKey(query) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getKey' on 'IDBIndex': 1 argument required, but only 0 present.");
      const s = checkIndex(this);
      const r = toRange(query, true);
      return request(s.ss.t, this, 'get', keyOfResult, s.ss.meta.name, s.ix.name, rangeArg(r), true);
    }
    getAll(query, count) {
      const s = checkIndex(this);
      return getAllRequest(s.ss, this, s.ix, query, count, 'values');
    }
    getAllKeys(query, count) {
      const s = checkIndex(this);
      return getAllRequest(s.ss, this, s.ix, query, count, 'keys');
    }
    getAllRecords(options) {
      const s = checkIndex(this);
      return getAllRequest(s.ss, this, s.ix, options === undefined ? {} : options, undefined, 'records');
    }
    count(query) {
      const s = checkIndex(this);
      const r = toRange(query, false);
      return request(s.ss.t, this, 'count', countOf, s.ss.meta.name, s.ix.name, rangeArg(r));
    }
    openCursor(query, direction = 'next') {
      const s = checkIndex(this);
      return openCursor(s.ss, this, s.ix, query, direction, false);
    }
    openKeyCursor(query, direction = 'next') {
      const s = checkIndex(this);
      return openCursor(s.ss, this, s.ix, query, direction, true);
    }
  }
  tag(IDBIndex, 'IDBIndex');
  global('IDBIndex', IDBIndex);

  // ============================================================ IDBCursor

  const DIRECTIONS = ['next', 'nextunique', 'prev', 'prevunique'];
  function openCursor(ss, source, ix, query, direction, keysOnly) {
    direction = String(direction);
    if (!DIRECTIONS.includes(direction)) throw new TypeError(`The provided value '${direction}' is not a valid enum value of type IDBCursorDirection.`);
    const range = toRange(query, false);
    const t = ss.t;
    const r = newRequest(IDBRequest, source, t.txn);
    const c = Object.create((keysOnly ? IDBCursor : IDBCursorWithValue).prototype);
    const cs = {
      kind: 'cursor', ss, source, ix, range, direction, keysOnly, request: r, t,
      key: undefined, keyEnc: null, primaryKey: undefined, pkEnc: null, value: undefined, gotValue: false, done: false,
    };
    S.set(c, cs);
    const entry = { id: N.nextId(), req: r, kind: 'cursor', decode: (type, v) => cursorResult(c, cs, v) };
    t.pending.push(entry);
    post(t, entry, 'cursor', ss.meta.name, ix ? ix.name : null, rangeArg(range), direction, keysOnly, null, null, null, null, 1);
    return r;
  }
  function cursorResult(c, cs, v) {
    if (v === null || v === undefined) {
      cs.done = true;
      cs.key = undefined;
      cs.primaryKey = undefined;
      cs.value = undefined;
      cs.gotValue = false;
      return null;
    }
    cs.keyEnc = bufferToKey(v[0]);
    cs.pkEnc = bufferToKey(v[1]);
    cs.key = decodeKey(cs.keyEnc);
    cs.primaryKey = decodeKey(cs.pkEnc);
    cs.value = cs.keysOnly ? undefined : readRecord(cs.ss.meta, [v[1], v[2]]);
    cs.gotValue = true;
    return c;
  }
  function checkCursor(c, write) {
    const cs = st(c, 'cursor');
    if (cs.t.state !== 'active') throw fail('TransactionInactiveError', 'The transaction is not active.');
    if (cs.ss.deleted || cs.ss.meta.deleted || (cs.ix && cs.ix.deleted)) throw fail('InvalidStateError', 'The cursor\'s source has been deleted.');
    if (write && cs.t.mode === 'readonly') throw fail('ReadOnlyError', 'The transaction is read-only.');
    return cs;
  }
  function iterate(c, cs, key, pk, count) {
    const rs = S.get(cs.request);
    rs.readyState = 'pending';
    cs.gotValue = false;
    const entry = { id: N.nextId(), req: cs.request, kind: 'cursor', decode: (type, v) => cursorResult(c, cs, v) };
    cs.t.pending.push(entry);
    post(cs.t, entry, 'cursor', cs.ss.meta.name, cs.ix ? cs.ix.name : null, rangeArg(cs.range), cs.direction, cs.keysOnly,
      keyToBuffer(cs.keyEnc), keyToBuffer(cs.pkEnc), key === null ? null : keyToBuffer(key), pk === null ? null : keyToBuffer(pk), count);
  }

  class IDBCursor {
    constructor() { illegal(); }
    get source() { return st(this, 'cursor').source; }
    get direction() { return st(this, 'cursor').direction; }
    get key() { return st(this, 'cursor').key; }
    get primaryKey() { return st(this, 'cursor').primaryKey; }
    get request() { return st(this, 'cursor').request; }
    advance(count) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'advance' on 'IDBCursor': 1 argument required, but only 0 present.");
      const n = enforceRange(count, 'count');
      if (n === 0 || n > 0xffffffff) throw new TypeError("Failed to execute 'advance' on 'IDBCursor': A count argument with value 0 (zero) was supplied, must be greater than 0.");
      const cs = checkCursor(this, false);
      if (!cs.gotValue) throw fail('InvalidStateError', 'The cursor is being iterated or has iterated past its end.');
      iterate(this, cs, null, null, n);
    }
    continue(key) {
      const cs = checkCursor(this, false);
      if (!cs.gotValue) throw fail('InvalidStateError', 'The cursor is being iterated or has iterated past its end.');
      let k = null;
      if (key !== undefined) {
        k = keyOrThrow(key);
        const forward = cs.direction === 'next' || cs.direction === 'nextunique';
        if (forward ? k <= cs.keyEnc : k >= cs.keyEnc) throw fail('DataError', 'The parameter is less than or equal to this cursor\'s position.');
      }
      iterate(this, cs, k, null, 1);
    }
    continuePrimaryKey(key, primaryKey) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'continuePrimaryKey' on 'IDBCursor': 2 arguments required, but only ${arguments.length} present.`);
      const cs = checkCursor(this, false);
      if (!cs.ix) throw fail('InvalidAccessError', "The cursor's source is not an index.");
      if (cs.direction === 'nextunique' || cs.direction === 'prevunique') throw fail('InvalidAccessError', "The cursor's direction is unique.");
      if (!cs.gotValue) throw fail('InvalidStateError', 'The cursor is being iterated or has iterated past its end.');
      const k = keyOrThrow(key);
      const pk = keyOrThrow(primaryKey);
      const forward = cs.direction === 'next';
      if (forward ? (k < cs.keyEnc || (k === cs.keyEnc && pk <= cs.pkEnc)) : (k > cs.keyEnc || (k === cs.keyEnc && pk >= cs.pkEnc))) {
        throw fail('DataError', 'The parameters are before this cursor\'s position.');
      }
      iterate(this, cs, k, pk, 1);
    }
    update(value) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'update' on 'IDBCursor': 1 argument required, but only 0 present.");
      const cs = checkCursor(this, true);
      if (!cs.gotValue || cs.keysOnly) throw fail('InvalidStateError', 'The cursor is being iterated, has iterated past its end, or is a key cursor.');
      const meta = cs.ss.meta;
      const { w, clone } = cloneForStore(cs.t, value);
      if (meta.keyPath !== null) {
        const kv = evaluatePath(clone, meta.keyPath);
        const k = kv === INVALID ? INVALID : toKey(kv);
        if (k === INVALID || k !== cs.pkEnc) throw fail('DataError', "The effective object store of this cursor uses in-line keys and evaluating the key path of the value parameter results in a different value than the cursor's effective key.");
      }
      const r = newRequest(IDBRequest, this, cs.t.txn);
      const entry = { id: N.nextId(), req: r, decode: keyOfResult, kind: 'put' };
      cs.t.pending.push(entry);
      postValue(cs.t, entry, meta.name, w, cs.pkEnc, true);
      return r;
    }
    delete() {
      const cs = checkCursor(this, true);
      if (!cs.gotValue || cs.keysOnly) throw fail('InvalidStateError', 'The cursor is being iterated, has iterated past its end, or is a key cursor.');
      const k = cs.pkEnc;
      return request(cs.t, this, 'delete', () => undefined, cs.ss.meta.name, [keyToBuffer(k), keyToBuffer(k), false, false]);
    }
  }
  tag(IDBCursor, 'IDBCursor');
  global('IDBCursor', IDBCursor);
  class IDBCursorWithValue extends IDBCursor {
    get value() { return st(this, 'cursor').value; }
  }
  tag(IDBCursorWithValue, 'IDBCursorWithValue');
  global('IDBCursorWithValue', IDBCursorWithValue);

  // ============================================================ service events

  function onOpened(id, conn, version, oldVersion, upgrade, storesJson) {
    const o = openRequests.get(id);
    // Another realm's request.
    if (!o) return;
    openRequests.delete(id);
    const stores = JSON.parse(storesJson);
    const dbs = newConnection(conn, o.name, version, stores, o.origin);
    const rs = S.get(o.req);
    rs.readyState = 'done';
    rs.result = dbs.db;
    rs.error = null;
    if (upgrade === null) {
      o.req.dispatchEvent(simpleEvent('success', false, false));
      return;
    }
    const scope = [...dbs.schema.keys()].sort();
    const t = makeTransaction(dbs, upgrade, scope, 'versionchange', 'default');
    t.oldVersion = oldVersion;
    t.openRequest = o;
    t.snapshot = new Map();
    for (const meta of dbs.schema.values()) {
      const saved = [...meta.indexes.values()];
      for (const ix of saved) ix.savedName = ix.name;
      t.snapshot.set(meta, { name: meta.name, indexes: saved });
    }
    dbs.upgrade = t;
    rs.transaction = t.txn;
    const threw = dispatchWithParents(o.req, new IDBVersionChangeEvent('upgradeneeded', { oldVersion, newVersion: version }), []);
    N.microtasks();
    if (threw && t.state !== 'finished') {
      abortTransaction(t, fail('AbortError', 'An upgradeneeded listener threw an exception.'));
      return;
    }
    if (t.state === 'active') t.state = 'inactive';
    maybeCommit(t);
  }

  function hook(e) {
    switch (e[0]) {
      case 'storage': storageChanged(e[1], e[2], e[3], e[4], e[5], e[6], e[7]); return;
      case 'opened': onOpened(e[1], e[2], e[3], e[4], e[5], e[6]); return;
      case 'failed': {
        const o = openRequests.get(e[1]);
        if (!o) return;
        openRequests.delete(e[1]);
        const rs = S.get(o.req);
        rs.readyState = 'done';
        rs.result = undefined;
        rs.error = fail(e[2], e[3]);
        o.req.dispatchEvent(simpleEvent('error', true, true));
        return;
      }
      case 'blocked': {
        const o = openRequests.get(e[1]);
        if (!o) return;
        o.req.dispatchEvent(new IDBVersionChangeEvent('blocked', { oldVersion: e[2], newVersion: e[3] }));
        return;
      }
      case 'versionchange': {
        const dbs = connections.get(e[1]);
        if (!dbs) return;
        if (!dbs.closePending) dbs.db.dispatchEvent(new IDBVersionChangeEvent('versionchange', { oldVersion: e[2], newVersion: e[3] }));
        N.idb('versionChangeDone', e[1]);
        return;
      }
      case 'forcedclose': {
        const dbs = connections.get(e[1]);
        if (dbs) closeConnection(dbs, true);
        return;
      }
      case 'deleted': {
        const o = openRequests.get(e[1]);
        if (!o) return;
        openRequests.delete(e[1]);
        const rs = S.get(o.req);
        rs.readyState = 'done';
        rs.result = undefined;
        rs.error = null;
        o.req.dispatchEvent(new IDBVersionChangeEvent('success', { oldVersion: e[2], newVersion: null }));
        return;
      }
      case 'result': {
        const t = transactions.get(e[1]);
        if (t) deliver(t, e[2], e[3]);
        return;
      }
      case 'txndone': {
        const t = transactions.get(e[1]);
        if (t) txnDone(t, e[2]);
        return;
      }
      default:
    }
  }
  // (Closed connections stay in the list.)
  N.registerBusyHook(() => openRequests.size + transactions.size > 0 || [...connections.values()].some((c) => !c.closePending));
  // Results for this realm's requests only; storage events for all.
  N.registerHook(function storageEvent(e) {
    try {
      hook(e);
    } catch (err) {
      queueTask(() => { throw err; });
    }
  });

  // ============================================================ Cache API

  const CACHE = new WeakMap();
  function cacheOrigin() {
    const origin = N.origin();
    if (origin === 'null' || !N.available()) throw fail('SecurityError', 'The Cache API is not available in this context.');
    return origin;
  }
  const headerList = (h) => {
    const out = [];
    if (h && typeof h.forEach === 'function') h.forEach((v, k) => out.push(String(k), String(v)));
    return out;
  };
  const stripFragment = (u) => { const i = u.indexOf('#'); return i < 0 ? u : u.slice(0, i); };
  function toRequest(input, what) {
    if (input instanceof G.Request) return input;
    return new G.Request(input);
  }
  const reqArg = (r) => [stripFragment(r.url), r.method, headerList(r.headers)];
  const optArg = (o) => {
    o = o || {};
    return [!!o.ignoreSearch, !!o.ignoreMethod, !!o.ignoreVary];
  };
  function makeResponse(arr) {
    const [status, statusText, headers, kind, url, body] = arr;
    const h = [];
    for (let i = 0; i + 1 < headers.length; i += 2) h.push([headers[i], headers[i + 1]]);
    const nullBody = status === 101 || status === 204 || status === 205 || status === 304;
    let res;
    if (status >= 200 && status <= 599) {
      res = new G.Response(nullBody ? null : body, { status, statusText, headers: h });
    } else {
      res = G.Response.error();
    }
    if (url) Object.defineProperty(res, 'url', { value: url, configurable: true, enumerable: true });
    if (kind && kind !== 'default') Object.defineProperty(res, 'type', { value: kind, configurable: true, enumerable: true });
    return res;
  }
  function makeRequest(arr) {
    const [url, method, headers] = arr;
    const h = [];
    for (let i = 0; i + 1 < headers.length; i += 2) h.push([headers[i], headers[i + 1]]);
    try {
      return new G.Request(url, { method, headers: h });
    } catch (e) {
      return new G.Request(url);
    }
  }
  const later = (f) => new Promise((resolve, reject) => {
    try { resolve(f()); } catch (e) { reject(e); }
  });

  class Cache {
    constructor() { illegal(); }
    match(request, options) {
      return later(() => {
        const c = CACHE.get(this);
        if (!c) throw new TypeError('Illegal invocation');
        const r = toRequest(request);
        if (!(options && options.ignoreMethod) && r.method !== 'GET') return undefined;
        const list = unwrap(N.cache(c.origin, 'match', c.name, reqArg(r), optArg(options), true));
        return list.length ? makeResponse(list[0][1]) : undefined;
      });
    }
    matchAll(request, options) {
      return later(() => {
        const c = CACHE.get(this);
        if (!c) throw new TypeError('Illegal invocation');
        let r = null;
        if (request !== undefined) {
          r = toRequest(request);
          if (!(options && options.ignoreMethod) && r.method !== 'GET') return [];
        }
        const list = unwrap(N.cache(c.origin, 'match', c.name, r ? reqArg(r) : null, optArg(options), false));
        return list.map((p) => makeResponse(p[1]));
      });
    }
    add(request) {
      return this.addAll([request]);
    }
    addAll(requests) {
      const c = CACHE.get(this);
      if (!c) return Promise.reject(new TypeError('Illegal invocation'));
      let reqs;
      try {
        reqs = Array.from(requests, (r) => toRequest(r));
        for (const r of reqs) {
          const scheme = r.url.split(':')[0];
          if (scheme !== 'http' && scheme !== 'https') throw new TypeError('Request scheme must be http or https.');
          if (r.method !== 'GET') throw new TypeError("Request method must be 'GET'.");
        }
      } catch (e) {
        return Promise.reject(e);
      }
      return Promise.all(reqs.map((r) => G.fetch(r))).then((responses) => {
        for (const res of responses) {
          if (!res.ok) throw new TypeError('A response in addAll was not ok.');
          const vary = res.headers.get('vary');
          if (vary && vary.split(',').some((f) => f.trim() === '*')) throw new TypeError('Vary header contains *.');
        }
        return Promise.all(responses.map((res) => res.arrayBuffer().then((b) => [res, b])));
      }).then((pairs) => {
        const entries = pairs.map(([res, body], i) => [reqArg(reqs[i]),
          [res.status, res.statusText, headerList(res.headers), res.type, res.url, body]]);
        unwrap(N.cache(c.origin, 'put', c.name, entries));
        return undefined;
      });
    }
    put(request, response) {
      const c = CACHE.get(this);
      if (!c) return Promise.reject(new TypeError('Illegal invocation'));
      let r;
      try {
        if (arguments.length < 2) throw new TypeError(`Failed to execute 'put' on 'Cache': 2 arguments required, but only ${arguments.length} present.`);
        r = toRequest(request);
        const scheme = r.url.split(':')[0];
        if (scheme !== 'http' && scheme !== 'https') throw new TypeError('Request scheme must be http or https.');
        if (r.method !== 'GET') throw new TypeError("Request method must be 'GET'.");
        if (!(response instanceof G.Response)) throw new TypeError("Failed to execute 'put' on 'Cache': parameter 2 is not of type 'Response'.");
        if (response.status === 206) throw new TypeError('Partial responses (206) are not supported.');
        const vary = response.headers.get('vary');
        if (vary && vary.split(',').some((f) => f.trim() === '*')) throw new TypeError('Vary header contains *.');
        if (response.bodyUsed) throw new TypeError('Response body is already used.');
      } catch (e) {
        return Promise.reject(e);
      }
      return response.arrayBuffer().then((body) => {
        unwrap(N.cache(c.origin, 'put', c.name, [[reqArg(r),
          [response.status, response.statusText, headerList(response.headers), response.type, response.url, body]]]));
        return undefined;
      });
    }
    delete(request, options) {
      return later(() => {
        const c = CACHE.get(this);
        if (!c) throw new TypeError('Illegal invocation');
        const r = toRequest(request);
        if (!(options && options.ignoreMethod) && r.method !== 'GET') return false;
        return unwrap(N.cache(c.origin, 'deleteEntries', c.name, reqArg(r), optArg(options)));
      });
    }
    keys(request, options) {
      return later(() => {
        const c = CACHE.get(this);
        if (!c) throw new TypeError('Illegal invocation');
        let r = null;
        if (request !== undefined) {
          r = toRequest(request);
          if (!(options && options.ignoreMethod) && r.method !== 'GET') return [];
        }
        const list = unwrap(N.cache(c.origin, 'keys', c.name, r ? reqArg(r) : null, optArg(options)));
        return list.map(makeRequest);
      });
    }
  }
  tag(Cache, 'Cache');
  global('Cache', Cache);

  class CacheStorage {
    constructor() { illegal(); }
    match(request, options) {
      return later(() => {
        const origin = cacheOrigin();
        const r = toRequest(request);
        if (!(options && options.ignoreMethod) && r.method !== 'GET') return undefined;
        const name = options && options.cacheName !== undefined ? String(options.cacheName) : null;
        const list = unwrap(N.cache(origin, 'match', name, reqArg(r), optArg(options), true));
        return list.length ? makeResponse(list[0][1]) : undefined;
      });
    }
    has(name) { return later(() => unwrap(N.cache(cacheOrigin(), 'has', String(name)))); }
    open(name) {
      return later(() => {
        const origin = cacheOrigin();
        name = String(name);
        unwrap(N.cache(origin, 'open', name));
        const c = Object.create(Cache.prototype);
        CACHE.set(c, { origin, name });
        return c;
      });
    }
    delete(name) { return later(() => unwrap(N.cache(cacheOrigin(), 'delete', String(name)))); }
    keys() { return later(() => unwrap(N.cache(cacheOrigin(), 'names'))); }
  }
  tag(CacheStorage, 'CacheStorage');
  global('CacheStorage', CacheStorage);
  const caches = Object.create(CacheStorage.prototype);
  // [SecureContext] in the standard; the secure-context flag is only known
  // after the preludes ran, so `caches` exists everywhere (its methods work
  // for any tuple origin).
  def(G, 'caches', { get: function caches_() { return caches; } });

  // ============================================================ StorageManager

  class StorageManager {
    constructor() { illegal(); }
    estimate() {
      return later(() => {
        const [usage, quota] = unwrap(N.query('estimate', cacheOrigin()));
        return { usage, quota };
      });
    }
    persist() { return later(() => unwrap(N.query('persist', cacheOrigin(), true))); }
    persisted() { return later(() => unwrap(N.query('persist', cacheOrigin(), false))); }
    // The origin private file system (fs.js, loaded on first use).
    getDirectory() {
      const fs = G.__rustomiumFs;
      return fs ? fs.root() : Promise.reject(fail('SecurityError', 'The origin private file system is not available.'));
    }
  }
  tag(StorageManager, 'StorageManager');
  global('StorageManager', StorageManager);
  const manager = Object.create(StorageManager.prototype);
  if (G.Navigator && G.Navigator.prototype) {
    def(G.Navigator.prototype, 'storage', { get: function storage() { return manager; } });
  }

  // ============================================================ DeprecatedStorageQuota
  // Chrome's prefixed quota API, still shipped: `navigator.webkitTemporaryStorage`
  // and `navigator.webkitPersistentStorage` (one object; the interface is not
  // exposed). Libraries that identify Chromium by its quirks call it
  // (detectIncognito: "Cannot read properties of undefined (reading
  // 'queryUsageAndQuota')" without it). Answers come from `estimate()`.
  const callback = (f, what) => {
    if (typeof f !== 'function') {
      throw new TypeError(`Failed to execute '${what}' on 'DeprecatedStorageQuota': The callback provided as parameter 1 is not a function.`);
    }
    return f;
  };
  const report = (f) => (e) => { if (typeof f === 'function') f(e); };
  class DeprecatedStorageQuota {
    constructor() { illegal(); }
    queryUsageAndQuota(usageCallback, errorCallback) {
      const ok = callback(usageCallback, 'queryUsageAndQuota');
      manager.estimate().then((e) => ok(e.usage, e.quota), report(errorCallback));
    }
    requestQuota(newQuotaInBytes, quotaCallback, errorCallback) {
      const want = Number(newQuotaInBytes);
      manager.estimate().then((e) => {
        if (typeof quotaCallback === 'function') quotaCallback(Math.max(0, Math.min(want || 0, e.quota)));
      }, report(errorCallback));
    }
  }
  tag(DeprecatedStorageQuota, 'DeprecatedStorageQuota');
  const quota = Object.create(DeprecatedStorageQuota.prototype);
  if (G.Navigator && G.Navigator.prototype) {
    def(G.Navigator.prototype, 'webkitTemporaryStorage', { get: function webkitTemporaryStorage() { return quota; } });
    def(G.Navigator.prototype, 'webkitPersistentStorage', { get: function webkitPersistentStorage() { return quota; } });
  }
})
