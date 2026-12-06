// The Streams Standard (https://streams.spec.whatwg.org/), in JavaScript:
// ReadableStream (default and byte sources, default and BYOB readers, tee,
// pipeTo/pipeThrough, async iteration, ReadableStream.from), WritableStream,
// TransformStream, the queuing strategies, TextEncoderStream /
// TextDecoderStream, CompressionStream / DecompressionStream,
// `Blob.prototype.stream()` and `Response.body` (over the already-buffered
// body). Follows the spec's algorithms closely for the default (non-byte)
// paths; byte streams share the default queue and BYOB reads copy out of
// it. Receives the compression codec natives as `N` (compression.rs).
(function (N) {
  'use strict';
  const G = globalThis;
  if (Object.prototype.hasOwnProperty.call(G, 'ReadableStream')) return;
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const S = new WeakMap(); // object → internal state
  const st = (o, kind) => {
    const s = S.get(o);
    if (!s || (kind && s.kind !== kind)) throw new TypeError('Illegal invocation');
    return s;
  };
  const handled = (p) => { p.catch(() => {}); return p; };
  const deferred = () => {
    let resolve, reject;
    const promise = new Promise((a, b) => { resolve = a; reject = b; });
    return { promise, resolve, reject };
  };
  let token = false;
  const make = (C, ...args) => { token = true; try { return new C(...args); } finally { token = false; } };
  const hwmOf = (strategy, dflt) => {
    const h = strategy && strategy.highWaterMark !== undefined ? Number(strategy.highWaterMark) : dflt;
    if (Number.isNaN(h) || h < 0) throw new RangeError('Invalid highWaterMark');
    return h;
  };
  const sizeOf = (strategy) => (strategy && typeof strategy.size === 'function' ? strategy.size : () => 1);
  const call = (obj, name, args) => {
    const f = obj && obj[name];
    if (f === undefined || f === null) return Promise.resolve();
    if (typeof f !== 'function') return Promise.reject(new TypeError(`${name} is not a function`));
    try { return Promise.resolve(f.apply(obj, args)); } catch (e) { return Promise.reject(e); }
  };

  // ------------------------------------------------------------------ ReadableStream
  class ReadableStreamDefaultController {
    constructor() { if (!token) illegal(); }
    get desiredSize() { return desiredSize(st(this, 'rctl').stream); }
    close() {
      const s = st(this, 'rctl').stream;
      if (s.closeRequested || s.state !== 'readable') throw new TypeError('The stream is not in a state that permits close');
      rsClose(s);
    }
    enqueue(chunk) {
      const s = st(this, 'rctl').stream;
      if (s.closeRequested || s.state !== 'readable') throw new TypeError('The stream is not in a state that permits enqueue');
      rsEnqueue(s, chunk);
    }
    error(e) { rsError(st(this, 'rctl').stream, e); }
  }
  class ReadableByteStreamController extends ReadableStreamDefaultController {
    get byobRequest() { return null; }
    enqueue(chunk) {
      if (!ArrayBuffer.isView(chunk)) throw new TypeError('chunk must be an ArrayBufferView');
      if (chunk.byteLength === 0) throw new TypeError('chunk must not be empty');
      super.enqueue(new Uint8Array(chunk.buffer.slice(chunk.byteOffset, chunk.byteOffset + chunk.byteLength)));
    }
  }
  const desiredSize = (s) => (s.state === 'errored' ? null : s.state === 'closed' ? 0 : s.hwm - s.queueSize);
  function rsEnqueue(s, chunk) {
    const r = s.reader;
    if (r && r.requests.length) {
      const req = r.requests.shift();
      req.chunk(chunk);
    } else {
      let size;
      try {
        size = Number(s.size(chunk));
        if (!(size >= 0) || size === Infinity) throw new RangeError('Invalid chunk size');
      } catch (e) {
        rsError(s, e);
        throw e;
      }
      s.queue.push([chunk, size]);
      s.queueSize += size;
    }
    pullIfNeeded(s);
  }
  function rsClose(s) {
    s.closeRequested = true;
    if (!s.queue.length) closeStream(s);
  }
  function closeStream(s) {
    if (s.state !== 'readable') return;
    s.state = 'closed';
    const r = s.reader;
    if (!r) return;
    for (const req of r.requests.splice(0)) req.close();
    r.closed.resolve();
  }
  function rsError(s, e) {
    if (s.state !== 'readable') return;
    s.queue = []; s.queueSize = 0;
    s.state = 'errored'; s.error = e;
    const r = s.reader;
    if (!r) return;
    for (const req of r.requests.splice(0)) req.error(e);
    r.closed.reject(e);
  }
  function pullIfNeeded(s) {
    const should = s.started && !s.closeRequested && s.state === 'readable' &&
      ((s.reader && s.reader.requests.length > 0) || desiredSize(s) > 0);
    if (!should) return;
    if (s.pulling) { s.pullAgain = true; return; }
    s.pulling = true;
    s.pull().then(() => {
      s.pulling = false;
      if (s.pullAgain) { s.pullAgain = false; pullIfNeeded(s); }
    }, (e) => rsError(s, e));
  }
  function rsCancel(s, reason) {
    s.disturbed = true;
    if (s.state === 'closed') return Promise.resolve();
    if (s.state === 'errored') return Promise.reject(s.error);
    s.queue = []; s.queueSize = 0;
    closeStream(s);
    return s.cancel(reason).then(() => undefined);
  }
  function setupReadable(stream, source, strategy, ctlClass, pull, cancel, start) {
    const s = {
      kind: 'rs', stream, state: 'readable', reader: null, disturbed: false, error: undefined,
      queue: [], queueSize: 0, closeRequested: false, started: false, pulling: false, pullAgain: false,
      hwm: hwmOf(strategy, ctlClass === ReadableByteStreamController ? 0 : 1),
      size: ctlClass === ReadableByteStreamController ? (c) => c.byteLength : sizeOf(strategy),
      bytes: ctlClass === ReadableByteStreamController,
    };
    S.set(stream, s);
    const controller = make(ctlClass);
    S.set(controller, { kind: 'rctl', stream: s });
    s.controller = controller;
    s.pull = () => pull(controller);
    s.cancel = (r) => cancel(r);
    let started;
    try { started = Promise.resolve(start(controller)); } catch (e) { started = Promise.reject(e); }
    started.then(() => { s.started = true; pullIfNeeded(s); }, (e) => rsError(s, e));
    return s;
  }

  class ReadableStream {
    constructor(source = undefined, strategy = {}) {
      if (source === null) throw new TypeError("Failed to construct 'ReadableStream': cannot be null");
      const src = source === undefined ? {} : source;
      if (token) return; // internal construction (setupReadable follows)
      const type = src.type === undefined ? undefined : String(src.type);
      if (type !== undefined && type !== 'bytes') throw new TypeError(`Invalid type: ${type}`);
      setupReadable(this, src, strategy,
        type === 'bytes' ? ReadableByteStreamController : ReadableStreamDefaultController,
        (c) => call(src, 'pull', [c]), (r) => call(src, 'cancel', [r]),
        (c) => (typeof src.start === 'function' ? src.start.call(src, c) : undefined));
    }
    get locked() { return st(this, 'rs').reader !== null; }
    cancel(reason) {
      let s;
      try { s = st(this, 'rs'); } catch (e) { return Promise.reject(e); }
      if (s.reader) return Promise.reject(new TypeError('Cannot cancel a locked stream'));
      return rsCancel(s, reason);
    }
    getReader(options = undefined) {
      const mode = options && options.mode !== undefined ? String(options.mode) : undefined;
      if (mode === 'byob') return make(ReadableStreamBYOBReader, this);
      if (mode !== undefined) throw new TypeError(`Invalid mode: ${mode}`);
      return make(ReadableStreamDefaultReader, this);
    }
    pipeThrough(transform, options = {}) {
      const { writable, readable } = transform || {};
      if ((S.get(writable) || {}).kind !== 'ws' || (S.get(readable) || {}).kind !== 'rs') throw new TypeError('Invalid transform stream');
      if (this.locked) throw new TypeError('Cannot pipe a locked stream');
      if (writable.locked) throw new TypeError('Cannot pipe to a locked stream');
      handled(this.pipeTo(writable, options));
      return readable;
    }
    pipeTo(dest, options = {}) {
      let s, ws;
      try { s = st(this, 'rs'); ws = st(dest, 'ws'); } catch (e) { return Promise.reject(e); }
      if (s.reader) return Promise.reject(new TypeError('Cannot pipe a locked stream'));
      if (ws.writer) return Promise.reject(new TypeError('Cannot pipe to a locked stream'));
      const preventClose = !!options.preventClose, preventAbort = !!options.preventAbort,
        preventCancel = !!options.preventCancel, signal = options.signal;
      const reader = this.getReader();
      const writer = dest.getWriter();
      s.disturbed = true;
      const done = deferred();
      let finished = false;
      const finish = (error, isError) => {
        if (finished) return;
        finished = true;
        writer.releaseLock();
        reader.releaseLock();
        if (signal) signal.removeEventListener('abort', onAbort);
        if (isError) done.reject(error); else done.resolve(undefined);
      };
      const onAbort = () => {
        const reason = signal.reason;
        const acts = [];
        if (!preventAbort && ws.state === 'writable') acts.push(writer.abort(reason));
        if (!preventCancel && s.state === 'readable') acts.push(reader.cancel(reason));
        Promise.all(acts).then(() => finish(reason, true), (e) => finish(e, true));
      };
      if (signal) {
        if (signal.aborted) { onAbort(); return done.promise; }
        signal.addEventListener('abort', onAbort);
      }
      let last = Promise.resolve();
      const loop = () => {
        if (finished) return;
        if (ws.state !== 'writable') {
          const e = ws.state === 'closed' ? new TypeError('The destination stream is closed') : ws.error;
          if (!preventCancel) handled(reader.cancel(e)).then(() => finish(e, true), (x) => finish(x, true));
          else finish(e, true);
          return;
        }
        writer.ready.then(() => reader.read()).then(({ value, done: end }) => {
          if (finished) return;
          if (end) {
            last.then(() => (preventClose ? undefined : writer.close()))
              .then(() => finish(undefined, false), (e) => finish(e, true));
            return;
          }
          last = handled(writer.write(value));
          loop();
        }, (e) => {
          if (finished) return;
          if (s.state === 'errored') {
            const err = s.error;
            if (!preventAbort) handled(writer.abort(err)).then(() => finish(err, true), (x) => finish(x, true));
            else finish(err, true);
          } else {
            const err = ws.state === 'errored' || ws.state === 'erroring' ? ws.error : e;
            if (!preventCancel) handled(reader.cancel(err)).then(() => finish(err, true), (x) => finish(x, true));
            else finish(err, true);
          }
        });
      };
      loop();
      return done.promise;
    }
    tee() {
      const reader = this.getReader();
      let reading = false, readAgain = false, canceled1 = false, canceled2 = false, reason1, reason2, b1, b2;
      const cancelled = deferred();
      const pull = () => {
        if (reading) { readAgain = true; return Promise.resolve(); }
        reading = true;
        reader.read().then(({ value, done }) => {
          queueMicrotask(() => {
            readAgain = false;
            if (done) {
              if (!canceled1) rsClose(st(b1, 'rs'));
              if (!canceled2) rsClose(st(b2, 'rs'));
              if (!canceled1 || !canceled2) cancelled.resolve();
              reading = false;
              return;
            }
            if (!canceled1) rsEnqueue(st(b1, 'rs'), value);
            if (!canceled2) rsEnqueue(st(b2, 'rs'), value);
            reading = false;
            if (readAgain) pull();
          });
        }, () => { reading = false; });
        return Promise.resolve();
      };
      const cancelBoth = () => handled(reader.cancel([reason1, reason2])).then(cancelled.resolve, cancelled.reject);
      b1 = make(ReadableStream);
      setupReadable(b1, {}, {}, ReadableStreamDefaultController, pull,
        (r) => { canceled1 = true; reason1 = r; if (canceled2) cancelBoth(); return cancelled.promise; }, () => {});
      b2 = make(ReadableStream);
      setupReadable(b2, {}, {}, ReadableStreamDefaultController, pull,
        (r) => { canceled2 = true; reason2 = r; if (canceled1) cancelBoth(); return cancelled.promise; }, () => {});
      handled(reader.closed).catch(() => {});
      reader.closed.catch((e) => {
        rsError(st(b1, 'rs'), e);
        rsError(st(b2, 'rs'), e);
        if (!canceled1 || !canceled2) cancelled.resolve();
      });
      return [b1, b2];
    }
    values(options = {}) {
      const reader = this.getReader();
      const preventCancel = !!(options && options.preventCancel);
      let ended = false;
      const it = Object.create(AsyncIteratorPrototype);
      it.next = () => {
        if (ended) return Promise.resolve({ value: undefined, done: true });
        return reader.read().then((r) => {
          if (r.done) { ended = true; reader.releaseLock(); }
          return r;
        }, (e) => { ended = true; reader.releaseLock(); throw e; });
      };
      it.return = (value) => {
        if (ended) return Promise.resolve({ value, done: true });
        ended = true;
        if (!preventCancel) {
          const p = reader.cancel(value);
          reader.releaseLock();
          return p.then(() => ({ value, done: true }));
        }
        reader.releaseLock();
        return Promise.resolve({ value, done: true });
      };
      return it;
    }
    static from(iterable) {
      const asyncIt = iterable && iterable[Symbol.asyncIterator];
      const syncIt = iterable && iterable[Symbol.iterator];
      if (typeof asyncIt !== 'function' && typeof syncIt !== 'function') throw new TypeError('ReadableStream.from: not iterable');
      const it = typeof asyncIt === 'function' ? asyncIt.call(iterable) : syncIt.call(iterable);
      return new ReadableStream({
        pull(c) {
          return Promise.resolve(it.next()).then((r) => {
            if (r.done) c.close();
            else return Promise.resolve(r.value).then((v) => c.enqueue(v));
          });
        },
        cancel(reason) { return typeof it.return === 'function' ? Promise.resolve(it.return(reason)).then(() => {}) : undefined; },
      }, { highWaterMark: 0 });
    }
  }
  const AsyncIteratorPrototype = Object.getPrototypeOf(Object.getPrototypeOf(async function* () {}).prototype);
  ReadableStream.prototype[Symbol.asyncIterator] = ReadableStream.prototype.values;

  class ReaderBase {
    constructor(stream) {
      if (!token) illegal();
      const s = st(stream, 'rs');
      if (s.reader) throw new TypeError('ReadableStream is locked');
      const r = { kind: 'reader', stream: s, requests: [], closed: deferred() };
      handled(r.closed.promise);
      S.set(this, r);
      s.reader = r;
      if (s.state === 'closed') r.closed.resolve();
      else if (s.state === 'errored') r.closed.reject(s.error);
    }
    get closed() { return st(this, 'reader').closed.promise; }
    cancel(reason) {
      let r;
      try { r = st(this, 'reader'); } catch (e) { return Promise.reject(e); }
      if (!r.stream) return Promise.reject(new TypeError('The reader has been released'));
      return rsCancel(r.stream, reason);
    }
    releaseLock() {
      const r = st(this, 'reader');
      const s = r.stream;
      if (!s) return;
      const e = new TypeError('Reader was released');
      if (s.state === 'readable') r.closed.reject(e);
      else { r.closed = deferred(); handled(r.closed.promise); r.closed.reject(e); }
      for (const req of r.requests.splice(0)) req.error(e);
      s.reader = null;
      r.stream = null;
    }
  }
  function readFrom(r, onChunk) {
    const s = r.stream;
    if (!s) return Promise.reject(new TypeError('The reader has been released'));
    s.disturbed = true;
    if (s.state === 'closed') return Promise.resolve(onChunk(undefined, true));
    if (s.state === 'errored') return Promise.reject(s.error);
    if (s.queue.length) {
      const [chunk, size] = s.queue.shift();
      s.queueSize -= size;
      if (s.queueSize < 1e-9) s.queueSize = 0;
      if (s.closeRequested && !s.queue.length) closeStream(s);
      else pullIfNeeded(s);
      return Promise.resolve(onChunk(chunk, false));
    }
    const d = deferred();
    r.requests.push({
      chunk: (c) => d.resolve(onChunk(c, false)),
      close: () => d.resolve(onChunk(undefined, true)),
      error: (e) => d.reject(e),
    });
    pullIfNeeded(s);
    return d.promise;
  }
  class ReadableStreamDefaultReader extends ReaderBase {
    constructor(stream) {
      const own = !token;
      token = true;
      try { super(stream); } finally { if (own) token = false; }
    }
    read() {
      let r;
      try { r = st(this, 'reader'); } catch (e) { return Promise.reject(e); }
      return readFrom(r, (value, done) => ({ value, done }));
    }
  }
  class ReadableStreamBYOBReader extends ReaderBase {
    constructor(stream) {
      const own = !token;
      if (!st(stream, 'rs').bytes) throw new TypeError('Cannot use a BYOB reader with a non-byte stream');
      token = true;
      try { super(stream); } finally { if (own) token = false; }
    }
    read(view) {
      let r;
      try { r = st(this, 'reader'); } catch (e) { return Promise.reject(e); }
      if (!ArrayBuffer.isView(view) || view.byteLength === 0) return Promise.reject(new TypeError('view must be a non-empty ArrayBufferView'));
      const s = r.stream;
      const Ctor = view.constructor;
      const per = view.BYTES_PER_ELEMENT || 1;
      return readFrom(r, (chunk, done) => {
        if (done) return { value: new Ctor(view.buffer, view.byteOffset, 0), done: true };
        const n = Math.min(chunk.byteLength, view.byteLength - (view.byteLength % per));
        const take = n - (n % per) || Math.min(chunk.byteLength, view.byteLength);
        new Uint8Array(view.buffer, view.byteOffset, take).set(chunk.subarray(0, take));
        if (take < chunk.byteLength && s) {
          const rest = chunk.subarray(take);
          s.queue.unshift([rest, rest.byteLength]);
          s.queueSize += rest.byteLength;
          if (s.state === 'closed') s.state = 'readable';
        }
        return { value: new Ctor(view.buffer, view.byteOffset, Math.floor(take / per)), done: false };
      });
    }
  }
  class ReadableStreamBYOBRequest { constructor() { illegal(); } }

  // ------------------------------------------------------------------ WritableStream
  class WritableStreamDefaultController {
    constructor() { if (!token) illegal(); }
    get signal() { return st(this, 'wctl').stream.abortController.signal; }
    error(e) {
      const s = st(this, 'wctl').stream;
      if (s.state === 'writable') wsError(s, e);
    }
  }
  function wsBackpressure(s) {
    const w = s.writer;
    const pressure = s.state === 'writable' && !s.closeRequested && s.hwm - s.queueSize <= 0;
    if (!w || pressure === w.pressure) return;
    w.pressure = pressure;
    if (pressure) { w.ready = deferred(); handled(w.ready.promise); } else w.ready.resolve();
  }
  function wsError(s, e) {
    if (s.state === 'errored' || s.state === 'closed') return;
    s.state = 'errored';
    s.error = e;
    s.abortController.abort(e);
    const w = s.writer;
    if (w) {
      w.closed.reject(e);
      if (!w.pressure) { w.ready = deferred(); handled(w.ready.promise); }
      w.ready.reject(e);
    }
  }
  class WritableStream {
    constructor(sink = undefined, strategy = {}) {
      if (sink === null) throw new TypeError("Failed to construct 'WritableStream': cannot be null");
      const snk = sink === undefined ? {} : sink;
      if (snk.type !== undefined) throw new RangeError('Invalid type');
      const s = {
        kind: 'ws', state: 'writable', writer: null, error: undefined, closeRequested: false,
        hwm: hwmOf(strategy, 1), size: sizeOf(strategy), queueSize: 0, abortController: new AbortController(),
      };
      S.set(this, s);
      const controller = make(WritableStreamDefaultController);
      S.set(controller, { kind: 'wctl', stream: s });
      let started;
      try {
        started = Promise.resolve(typeof snk.start === 'function' ? snk.start.call(snk, controller) : undefined);
      } catch (e) { started = Promise.reject(e); }
      s.chain = started.then(() => {}, (e) => { wsError(s, e); });
      s.write = (chunk) => call(snk, 'write', [chunk, controller]);
      s.close = () => call(snk, 'close', []);
      s.abort = (r) => call(snk, 'abort', [r]);
    }
    get locked() { return st(this, 'ws').writer !== null; }
    abort(reason) {
      let s;
      try { s = st(this, 'ws'); } catch (e) { return Promise.reject(e); }
      if (s.writer) return Promise.reject(new TypeError('Cannot abort a locked stream'));
      return wsAbort(s, reason);
    }
    close() {
      let s;
      try { s = st(this, 'ws'); } catch (e) { return Promise.reject(e); }
      if (s.writer) return Promise.reject(new TypeError('Cannot close a locked stream'));
      return wsClose(s);
    }
    getWriter() { return make(WritableStreamDefaultWriter, this); }
  }
  function wsAbort(s, reason) {
    if (s.state === 'closed' || s.state === 'errored') return Promise.resolve();
    wsError(s, reason);
    return s.abort(reason).then(() => undefined);
  }
  function wsClose(s) {
    if (s.state !== 'writable' || s.closeRequested) return Promise.reject(new TypeError('The stream is closed or closing'));
    s.closeRequested = true;
    const p = s.chain.then(() => {
      if (s.state !== 'writable') throw s.error;
      return s.close();
    }).then(() => {
      s.state = 'closed';
      if (s.writer) s.writer.closed.resolve();
    }, (e) => { wsError(s, e); throw e; });
    s.chain = p.then(() => {}, () => {});
    return p;
  }
  function wsWrite(s, chunk) {
    if (s.state !== 'writable' || s.closeRequested) {
      return Promise.reject(s.state === 'errored' ? s.error : new TypeError('The stream is closed or closing'));
    }
    let size;
    try {
      size = Number(s.size(chunk));
      if (!(size >= 0) || size === Infinity) throw new RangeError('Invalid chunk size');
    } catch (e) {
      wsError(s, e);
      return Promise.reject(e);
    }
    s.queueSize += size;
    wsBackpressure(s);
    const p = s.chain.then(() => {
      if (s.state !== 'writable') throw s.error;
      return s.write(chunk);
    }).then(() => {
      s.queueSize = Math.max(0, s.queueSize - size);
      wsBackpressure(s);
    }, (e) => { wsError(s, e); throw e; });
    s.chain = p.then(() => {}, () => {});
    return p;
  }
  class WritableStreamDefaultWriter {
    constructor(stream) {
      if (!token) illegal();
      const s = st(stream, 'ws');
      if (s.writer) throw new TypeError('WritableStream is locked');
      const w = { kind: 'writer', stream: s, closed: deferred(), ready: deferred(), pressure: false };
      handled(w.closed.promise); handled(w.ready.promise);
      S.set(this, w);
      s.writer = w;
      if (s.state === 'closed') { w.closed.resolve(); w.ready.resolve(); }
      else if (s.state === 'errored') { w.closed.reject(s.error); w.ready.reject(s.error); }
      else {
        w.pressure = !(s.hwm - s.queueSize > 0);
        if (!w.pressure) w.ready.resolve();
      }
    }
    get closed() { return st(this, 'writer').closed.promise; }
    get ready() { return st(this, 'writer').ready.promise; }
    get desiredSize() {
      const w = st(this, 'writer');
      if (!w.stream) throw new TypeError('The writer has been released');
      const s = w.stream;
      return s.state === 'errored' ? null : s.state === 'closed' ? 0 : s.hwm - s.queueSize;
    }
    abort(reason) {
      const w = st(this, 'writer');
      return w.stream ? wsAbort(w.stream, reason) : Promise.reject(new TypeError('The writer has been released'));
    }
    close() {
      const w = st(this, 'writer');
      return w.stream ? wsClose(w.stream) : Promise.reject(new TypeError('The writer has been released'));
    }
    write(chunk) {
      const w = st(this, 'writer');
      return w.stream ? wsWrite(w.stream, chunk) : Promise.reject(new TypeError('The writer has been released'));
    }
    releaseLock() {
      const w = st(this, 'writer');
      const s = w.stream;
      if (!s) return;
      const e = new TypeError('Writer was released');
      w.ready = deferred(); handled(w.ready.promise); w.ready.reject(e);
      w.closed = deferred(); handled(w.closed.promise); w.closed.reject(e);
      s.writer = null;
      w.stream = null;
    }
  }

  // ------------------------------------------------------------------ TransformStream
  class TransformStreamDefaultController {
    constructor() { if (!token) illegal(); }
    get desiredSize() { return desiredSize(st(this, 'tctl').readable); }
    enqueue(chunk) {
      const t = st(this, 'tctl');
      const r = t.readable;
      if (r.closeRequested || r.state !== 'readable') throw new TypeError('Readable side is not in a state that permits enqueue');
      rsEnqueue(r, chunk);
    }
    error(e) { tsError(st(this, 'tctl'), e); }
    terminate() {
      const t = st(this, 'tctl');
      if (t.readable.state === 'readable' && !t.readable.closeRequested) rsClose(t.readable);
      wsError(t.writable, new TypeError('The transform stream has been terminated'));
    }
  }
  function tsError(t, e) {
    rsError(t.readable, e);
    wsError(t.writable, e);
  }
  class TransformStream {
    constructor(transformer = undefined, writableStrategy = {}, readableStrategy = {}) {
      const tr = transformer === undefined || transformer === null ? {} : transformer;
      if (tr.readableType !== undefined) throw new RangeError('Invalid readableType');
      if (tr.writableType !== undefined) throw new RangeError('Invalid writableType');
      const controller = make(TransformStreamDefaultController);
      const t = { kind: 'tctl' };
      S.set(controller, t);
      const startPromise = deferred();
      const transform = typeof tr.transform === 'function'
        ? (chunk) => call(tr, 'transform', [chunk, controller])
        : (chunk) => { try { controller.enqueue(chunk); return Promise.resolve(); } catch (e) { return Promise.reject(e); } };
      const w = new WritableStream({
        start: () => startPromise.promise,
        write: (chunk) => transform(chunk),
        close: () => call(tr, 'flush', [controller]).then(() => {
          if (t.readable.state === 'readable' && !t.readable.closeRequested) rsClose(t.readable);
        }, (e) => { rsError(t.readable, e); throw e; }),
        abort: (reason) => { rsError(t.readable, reason); return call(tr, 'cancel', [reason]); },
      }, writableStrategy);
      t.writable = st(w, 'ws');
      const r = make(ReadableStream);
      setupReadable(r, {}, Object.assign({ highWaterMark: 0 }, readableStrategy), ReadableStreamDefaultController,
        () => Promise.resolve(),
        (reason) => { wsError(t.writable, reason); return call(tr, 'cancel', [reason]); },
        () => startPromise.promise);
      t.readable = st(r, 'rs');
      let started;
      try {
        started = Promise.resolve(typeof tr.start === 'function' ? tr.start.call(tr, controller) : undefined);
      } catch (e) { started = Promise.reject(e); }
      started.then(startPromise.resolve, (e) => { startPromise.reject(e); tsError(t, e); });
      S.set(this, { kind: 'ts', r, w });
    }
    get readable() { return st(this, 'ts').r; }
    get writable() { return st(this, 'ts').w; }
  }

  // ------------------------------------------------------------------ strategies
  class CountQueuingStrategy {
    constructor(init) {
      if (!init || init.highWaterMark === undefined) throw new TypeError('highWaterMark is required');
      Object.defineProperty(this, '_hwm', { value: Number(init.highWaterMark) });
    }
    get highWaterMark() { return this._hwm; }
    get size() { return countSize; }
  }
  const countSize = function size() { return 1; };
  class ByteLengthQueuingStrategy {
    constructor(init) {
      if (!init || init.highWaterMark === undefined) throw new TypeError('highWaterMark is required');
      Object.defineProperty(this, '_hwm', { value: Number(init.highWaterMark) });
    }
    get highWaterMark() { return this._hwm; }
    get size() { return byteSize; }
  }
  const byteSize = function size(chunk) { return chunk.byteLength; };

  // ------------------------------------------------------------------ encoding streams
  class TextEncoderStream {
    constructor() {
      const enc = new TextEncoder();
      let pending = '';
      const t = new TransformStream({
        transform(chunk, c) {
          let s = pending + String(chunk);
          pending = '';
          const last = s.charCodeAt(s.length - 1);
          if (last >= 0xd800 && last <= 0xdbff) { pending = s[s.length - 1]; s = s.slice(0, -1); }
          if (s) c.enqueue(enc.encode(s));
        },
        flush(c) { if (pending) c.enqueue(enc.encode('�')); },
      });
      Object.defineProperty(this, '_t', { value: t });
    }
    get encoding() { return 'utf-8'; }
    get readable() { return this._t.readable; }
    get writable() { return this._t.writable; }
  }
  class TextDecoderStream {
    constructor(label = 'utf-8', options = {}) {
      const dec = new TextDecoder(label, options);
      const t = new TransformStream({
        transform(chunk, c) {
          const bytes = chunk instanceof ArrayBuffer ? new Uint8Array(chunk) : chunk;
          if (!ArrayBuffer.isView(bytes)) throw new TypeError('chunk must be a BufferSource');
          const s = dec.decode(bytes, { stream: true });
          if (s) c.enqueue(s);
        },
        flush(c) { const s = dec.decode(); if (s) c.enqueue(s); },
      });
      Object.defineProperty(this, '_t', { value: t });
      Object.defineProperty(this, '_d', { value: dec });
    }
    get encoding() { return this._d.encoding; }
    get fatal() { return this._d.fatal; }
    get ignoreBOM() { return this._d.ignoreBOM; }
    get readable() { return this._t.readable; }
    get writable() { return this._t.writable; }
  }

  // ------------------------------------------------------------------ compression streams
  // https://compression.spec.whatwg.org/. The codec (compression.rs) takes
  // one input chunk at a time and hands its output out in bounded pieces;
  // each write enqueues them on the readable side, waiting for the reader
  // whenever MAX_QUEUED pieces are queued, so a decompression bomb streams
  // out at the reader's pace instead of filling memory.
  const abByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  const abSlice = ArrayBuffer.prototype.slice;
  const isArrayBuffer = (x) => { try { abByteLength.call(x); return true; } catch { return false; } };
  const viewBuffer = (v) => (v instanceof DataView ? dvBuffer.call(v) : taBuffer.call(v));
  const TypedArray = Object.getPrototypeOf(Uint8Array);
  const taBuffer = Object.getOwnPropertyDescriptor(TypedArray.prototype, 'buffer').get;
  const taOffset = Object.getOwnPropertyDescriptor(TypedArray.prototype, 'byteOffset').get;
  const taLength = Object.getOwnPropertyDescriptor(TypedArray.prototype, 'byteLength').get;
  const dvBuffer = Object.getOwnPropertyDescriptor(DataView.prototype, 'buffer').get;
  const dvOffset = Object.getOwnPropertyDescriptor(DataView.prototype, 'byteOffset').get;
  const dvLength = Object.getOwnPropertyDescriptor(DataView.prototype, 'byteLength').get;
  const MAX_QUEUED = 16;
  // A copy of a BufferSource chunk as a fresh ArrayBuffer (TypeError for
  // anything else, including views of a SharedArrayBuffer).
  const chunkBytes = (chunk) => {
    if (isArrayBuffer(chunk)) return abSlice.call(chunk, 0);
    if (ArrayBuffer.isView(chunk)) {
      const dv = chunk instanceof DataView;
      const buf = viewBuffer(chunk);
      if (isArrayBuffer(buf)) {
        const off = (dv ? dvOffset : taOffset).call(chunk);
        return abSlice.call(buf, off, off + (dv ? dvLength : taLength).call(chunk));
      }
    }
    throw new TypeError("The provided value is not of type '(ArrayBuffer or ArrayBufferView)'");
  };
  function codecStreams(self, format, decompress, what) {
    if (format === undefined) throw new TypeError(`Failed to construct '${what}': 1 argument required, but only 0 present.`);
    const name = String(format);
    const codec = N.zCreate(name, decompress);
    if (codec === null) {
      throw new TypeError(`Failed to construct '${what}': The provided value '${name}' is not a valid enum value of type CompressionFormat.`);
    }
    let waiter = null;
    const wake = () => { if (waiter) { const w = waiter; waiter = null; w(); } };
    let ws = null;
    const r = make(ReadableStream);
    const rs = setupReadable(r, {}, { highWaterMark: 0 }, ReadableStreamDefaultController,
      () => { wake(); return Promise.resolve(); },
      (reason) => { if (ws) wsError(ws, reason); wake(); return Promise.resolve(); },
      () => undefined);
    const fail = (e) => { rsError(rs, e); throw e; };
    // Enqueues the output of the input so far (and its end with `last`).
    const drain = async (last) => {
      for (;;) {
        if (rs.state !== 'readable') throw rs.state === 'errored' ? rs.error : new TypeError('The stream was canceled');
        const out = N.zPull(codec, last);
        if (out === null) return;
        rsEnqueue(rs, new Uint8Array(out));
        if (rs.queue.length >= MAX_QUEUED) await new Promise((res) => { waiter = res; });
      }
    };
    const w = new WritableStream({
      write(chunk) {
        try { N.zPush(codec, chunkBytes(chunk)); } catch (e) { rsError(rs, e); return Promise.reject(e); }
        return drain(false).catch(fail);
      },
      close() {
        return drain(true).then(() => {
          if (rs.state === 'readable' && !rs.closeRequested) rsClose(rs);
        }, fail);
      },
      abort(reason) { rsError(rs, reason); wake(); },
    });
    ws = st(w, 'ws');
    S.set(self, { kind: 'codec', r, w });
  }
  class CompressionStream {
    constructor(format) { codecStreams(this, format, false, 'CompressionStream'); }
    get readable() { return st(this, 'codec').r; }
    get writable() { return st(this, 'codec').w; }
  }
  class DecompressionStream {
    constructor(format) { codecStreams(this, format, true, 'DecompressionStream'); }
    get readable() { return st(this, 'codec').r; }
    get writable() { return st(this, 'codec').w; }
  }

  const classes = {
    ReadableStream, ReadableStreamDefaultReader, ReadableStreamBYOBReader, ReadableStreamBYOBRequest,
    ReadableStreamDefaultController, ReadableByteStreamController, WritableStream, WritableStreamDefaultWriter,
    WritableStreamDefaultController, TransformStream, TransformStreamDefaultController, CountQueuingStrategy,
    ByteLengthQueuingStrategy, TextEncoderStream, TextDecoderStream, CompressionStream, DecompressionStream,
  };
  for (const name of Object.keys(classes)) {
    tag(classes[name], name);
    if (name === 'TextEncoderStream' && typeof G.TextEncoder !== 'function') continue;
    if (name === 'TextDecoderStream' && typeof G.TextDecoder !== 'function') continue;
    if (name.endsWith('CompressionStream') && !(N && N.zCreate)) continue;
    global(name, classes[name]);
  }

  // A stream over bytes produced on first pull (`Blob.stream()`,
  // `Response.body` over the buffered body).
  const lazyBytes = (produce) => new ReadableStream({
    type: 'bytes',
    pull(c) {
      return Promise.resolve(produce()).then((buf) => {
        const u = buf instanceof Uint8Array ? buf : new Uint8Array(buf);
        if (u.byteLength) c.enqueue(u);
        c.close();
      });
    },
  });
  if (G.Blob && typeof G.Blob.prototype.stream !== 'function') {
    Object.defineProperty(G.Blob.prototype, 'stream', {
      value: function stream() { const b = this; return lazyBytes(() => b.arrayBuffer()); },
      writable: true, configurable: true, enumerable: true,
    });
  }
  // https://fetch.spec.whatwg.org/#dom-body-body: a body that is a stream
  // (a streamed fetch() response, a body made from a ReadableStream) is
  // that stream; reading the stream of a buffered body consumes it.
  // `bodyUsed` is also true once the stream was read from (disturbed).
  if (G.Response) {
    const bodies = new WeakMap();
    const P = G.Response.prototype;
    const desc = Object.getOwnPropertyDescriptor(P, 'body');
    const usedDesc = Object.getOwnPropertyDescriptor(P, 'bodyUsed');
    const own = (r) => (desc && desc.get ? desc.get.call(r) : null);
    const disturbed = (s) => {
      const x = s && S.get(s);
      return !!(x && x.disturbed);
    };
    if (usedDesc && usedDesc.configurable && usedDesc.get) {
      Object.defineProperty(P, 'bodyUsed', {
        get() { return usedDesc.get.call(this) || disturbed(own(this)); },
        configurable: true, enumerable: true,
      });
    }
    if (desc && desc.configurable) {
      Object.defineProperty(P, 'body', {
        get() {
          if ([101, 103, 204, 205, 304].includes(this.status)) return null;
          const real = own(this);
          if (real) return real;
          let s = bodies.get(this);
          if (!s) {
            const res = this;
            if (usedDesc && usedDesc.get && usedDesc.get.call(res)) return null;
            s = lazyBytes(() => res.arrayBuffer());
            bodies.set(this, s);
          }
          return s;
        },
        configurable: true, enumerable: true,
      });
    }
  }
})
