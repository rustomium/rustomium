// The File System Standard (https://fs.spec.whatwg.org/) and File System
// Access (https://wicg.github.io/file-system-access/): FileSystemHandle,
// FileSystemFileHandle, FileSystemDirectoryHandle,
// FileSystemWritableFileStream, FileSystemSyncAccessHandle (dedicated
// workers), the origin private file system (`navigator.storage
// .getDirectory()`, through the `__rustomiumFs` hook) and, in windows, the
// pickers. Handles name an entry by root (0: the origin private file
// system; n: a file or directory the user picked, grant n) and path; the
// storage service does every operation (fs.rs, rustomium_storage::fs).
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const S = new WeakMap();
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (name, msg) => (name === 'TypeError' ? new TypeError(msg) : new DOMException(msg, name));
  const unwrap = (r) => {
    if (r[0]) return r[1];
    throw fail(r[1], r[2]);
  };
  const later = (f) => new Promise((resolve, reject) => {
    try { resolve(f()); } catch (e) { reject(e); }
  });
  const st = (o, kind) => {
    const s = o !== null && (typeof o === 'object' || typeof o === 'function') ? S.get(o) : undefined;
    if (!s || (kind && s.kind !== kind) || (!kind && !s.handle)) throw new TypeError('Illegal invocation');
    return s;
  };
  const validName = (n) => n !== '' && n !== '.' && n !== '..' && !n.includes('/') && !n.includes('\\') && !n.includes('\0');
  const checkName = (n, what) => {
    if (!validName(n)) throw new TypeError(`Failed to execute '${what}': Name is not allowed.`);
    return n;
  };
  const secure = () => {
    if (G.isSecureContext === false) throw fail('SecurityError', 'The file system is only available in secure contexts.');
  };
  // WebIDL `[EnforceRange] unsigned long long`.
  const enforce = (v, what) => {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(`${what} is not a finite number.`);
    const t = Math.trunc(n);
    if (t < 0 || t > Number.MAX_SAFE_INTEGER) throw new TypeError(`${what} is outside the valid range.`);
    return t;
  };
  const dict = (o, what) => {
    if (o === undefined || o === null) return {};
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError(`Failed to execute '${what}': The provided value is not of type 'Object'.`);
    return o;
  };
  const enumValue = (v, allowed, dflt, what) => {
    if (v === undefined) return dflt;
    const s = String(v);
    if (!allowed.includes(s)) throw new TypeError(`Failed to execute '${what}': The provided value '${s}' is not a valid enum value.`);
    return s;
  };
  // ArrayBuffer, SharedArrayBuffer or a view → [buffer, offset, length].
  const abByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  const sabByteLength = typeof SharedArrayBuffer === 'function'
    ? Object.getOwnPropertyDescriptor(SharedArrayBuffer.prototype, 'byteLength').get : null;
  const bufferLength = (b) => {
    try { return abByteLength.call(b); } catch (e) { /* not an ArrayBuffer */ }
    if (sabByteLength) {
      try { return sabByteLength.call(b); } catch (e) { /* not a SharedArrayBuffer */ }
    }
    return -1;
  };
  const bufferSource = (v) => {
    if (ArrayBuffer.isView(v)) return [v.buffer, v.byteOffset, v.byteLength];
    const n = v !== null && typeof v === 'object' ? bufferLength(v) : -1;
    return n >= 0 ? [v, 0, n] : null;
  };
  const isBlob = (v) => typeof G.Blob === 'function' && v instanceof G.Blob;

  // ------------------------------------------------------------ handles

  function make(C, kind, root, path, name) {
    const h = Object.create(C.prototype);
    S.set(h, { handle: true, kind, root, path, name });
    return h;
  }
  const makeFile = (root, path, name) => make(FileSystemFileHandle, 'file', root, path, name);
  const makeDir = (root, path, name) => make(FileSystemDirectoryHandle, 'directory', root, path, name);
  const samePath = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

  // Write access to a picked entry: asks the browser (a prompt) when the
  // permission is not granted yet.
  async function needWrite(s, what) {
    if (s.root === 0) return;
    const state = unwrap(N.fs('permission', s.root, null, true));
    if (state === 'granted') return;
    // Asking needs user activation (and a document that may ask).
    const asked = state === 'prompt' && N.activation(false) ? await requestWrite(s) : 'denied';
    if (asked !== 'granted') throw fail('NotAllowedError', `Failed to execute '${what}': The user did not allow changes.`);
  }
  // Runs `f` now for the origin private file system (so operations take
  // effect in the order they are called, as their locks do), after the
  // write permission check for a picked entry.
  const op = (s, what, f) => (s.root === 0 ? later(f) : needWrite(s, what).then(f));

  // Moves and removals in progress: until their promise settles, the
  // entries they touch cannot get a writable stream or an access handle
  // (as with Chrome, where they run in the browser and hold a lock).
  const pending = new Map();
  const entryKey = (root, path) => root + '|' + path.join('/');
  const busy = (s) => pending.has(entryKey(s.root, s.path));
  const hold = (keys, p) => {
    for (const k of keys) pending.set(k, (pending.get(k) || 0) + 1);
    const done = () => {
      for (const k of keys) {
        const n = pending.get(k) - 1;
        if (n > 0) pending.set(k, n); else pending.delete(k);
      }
    };
    p.then(done, done);
    return p;
  };
  const busyError = () => fail('NoModificationAllowedError', 'The entry is being moved or removed.');
  const requestWrite = (s) => new Promise((resolve) => {
    if (!N.requestWrite(s.root, s.kind === 'directory', (r) => resolve(String(r)))) resolve('denied');
  });

  class FileSystemHandle {
    constructor() { illegal(); }
    get kind() { return st(this).kind; }
    get name() { return st(this).name; }
    isSameEntry(other) {
      return later(() => {
        const a = st(this);
        const b = other !== null && typeof other === 'object' ? S.get(other) : undefined;
        if (!b || !b.handle) throw new TypeError("Failed to execute 'isSameEntry' on 'FileSystemHandle': parameter 1 is not of type 'FileSystemHandle'.");
        if (a.kind !== b.kind) return false;
        if (a.root === b.root) return samePath(a.path, b.path);
        if (a.root === 0 || b.root === 0) return false;
        return unwrap(N.fs('same', a.root, a.path, b.root, b.path));
      });
    }
    queryPermission(descriptor) {
      return later(() => {
        const s = st(this);
        const mode = enumValue(dict(descriptor, 'queryPermission').mode, ['read', 'readwrite'], 'read', 'queryPermission');
        if (s.root === 0) return 'granted';
        return unwrap(N.fs('permission', s.root, null, mode === 'readwrite'));
      });
    }
    requestPermission(descriptor) {
      return later(() => {
        const s = st(this);
        const mode = enumValue(dict(descriptor, 'requestPermission').mode, ['read', 'readwrite'], 'read', 'requestPermission');
        if (s.root === 0) return 'granted';
        const state = unwrap(N.fs('permission', s.root, null, mode === 'readwrite'));
        if (state !== 'prompt' || mode !== 'readwrite') return state;
        if (!N.activation(false)) {
          throw fail('SecurityError', "Failed to execute 'requestPermission': User activation is required to request permissions.");
        }
        return requestWrite(s);
      });
    }
    remove(options) {
      let s;
      let recursive;
      try {
        s = st(this);
        recursive = !!dict(options, 'remove').recursive;
      } catch (e) {
        return Promise.reject(e);
      }
      const key = entryKey(s.root, s.path);
      return hold([key], op(s, 'remove', () => {
        unwrap(N.fs('remove', s.root, s.path, null, recursive));
      }));
    }
    move(destination, newName) {
      let s;
      let dest = null;
      let name;
      try {
        s = st(this);
        const d = destination !== null && typeof destination === 'object' ? S.get(destination) : undefined;
        if (d && d.handle && d.kind === 'directory') {
          dest = d;
          name = newName === undefined ? s.name : String(newName);
        } else {
          if (arguments.length < 1) throw new TypeError("Failed to execute 'move': 1 argument required, but only 0 present.");
          name = String(destination);
        }
        checkName(name, 'move');
      } catch (e) {
        return Promise.reject(e);
      }
      const to = (dest ? dest.path : s.path.slice(0, -1)).concat([name]);
      const keys = [entryKey(s.root, s.path), entryKey(dest ? dest.root : s.root, to)];
      return hold(keys, op(s, 'move', () => {
        unwrap(N.fs('move', s.root, s.path, s.kind, dest ? dest.root : null, dest ? dest.path : null, name));
        s.path = to;
        s.name = name;
      }));
    }
  }
  tag(FileSystemHandle, 'FileSystemHandle');

  // ------------------------------------------------------------ files

  class FileSystemFileHandle extends FileSystemHandle {
    constructor() { illegal(); }
    getFile() {
      return later(() => {
        const s = st(this, 'file');
        const [data, modified] = unwrap(N.fs('read', s.root, s.path));
        return new G.File([data], s.name, { lastModified: modified });
      });
    }
    createWritable(options) {
      let s;
      let keep;
      let mode;
      try {
        s = st(this, 'file');
        const o = dict(options, 'createWritable');
        keep = !!o.keepExistingData;
        mode = enumValue(o.mode, ['siloed', 'exclusive'], 'siloed', 'createWritable');
      } catch (e) {
        return Promise.reject(e);
      }
      return op(s, 'createWritable', () => {
        if (busy(s)) throw busyError();
        const [id, size] = unwrap(N.fs('openWritable', s.root, s.path, keep, mode === 'exclusive'));
        return makeWritable(id, size, mode);
      });
    }
  }
  tag(FileSystemFileHandle, 'FileSystemFileHandle');
  // [Exposed=DedicatedWorker]
  if (typeof G.DedicatedWorkerGlobalScope === 'function' && G instanceof G.DedicatedWorkerGlobalScope) {
    Object.defineProperty(FileSystemFileHandle.prototype, 'createSyncAccessHandle', {
      value: function createSyncAccessHandle(options) {
        return later(() => {
          const s = st(this, 'file');
          const mode = enumValue(dict(options, 'createSyncAccessHandle').mode,
            ['readwrite', 'read-only', 'readwrite-unsafe'], 'readwrite', 'createSyncAccessHandle');
          if (busy(s)) throw busyError();
          const id = unwrap(N.sahOpen(s.root, s.path, mode));
          const h = Object.create(FileSystemSyncAccessHandle.prototype);
          S.set(h, { kind: 'sah', id, mode, cursor: 0, closed: false });
          return h;
        });
      },
      writable: true, configurable: true, enumerable: true,
    });
  }

  // ------------------------------------------------------------ directories

  const AsyncIteratorPrototype = Object.getPrototypeOf(Object.getPrototypeOf(async function* () {}).prototype);
  const IteratorProto = Object.create(AsyncIteratorPrototype);
  Object.defineProperty(IteratorProto, 'next', {
    value: function next() {
      return later(() => {
        const it = st(this, 'iterator');
        if (it.list === null) {
          const d = it.dir;
          it.list = unwrap(N.fs('list', d.root, d.path));
        }
        if (it.index >= it.list.length) return { value: undefined, done: true };
        const [name, kind] = it.list[it.index++];
        const d = it.dir;
        const path = d.path.concat([name]);
        const handle = kind === 'directory' ? makeDir(d.root, path, name) : makeFile(d.root, path, name);
        const value = it.what === 'keys' ? name : it.what === 'values' ? handle : [name, handle];
        return { value, done: false };
      });
    },
    writable: true, configurable: true, enumerable: true,
  });
  Object.defineProperty(IteratorProto, Symbol.toStringTag, { value: 'FileSystemDirectoryHandle AsyncIterator', configurable: true });
  const iterate = (h, what) => {
    const it = Object.create(IteratorProto);
    // The entries are listed on the first `next()`.
    S.set(it, { kind: 'iterator', dir: st(h, 'directory'), what, list: null, index: 0 });
    return it;
  };

  class FileSystemDirectoryHandle extends FileSystemHandle {
    constructor() { illegal(); }
    removeEntry(name, options) {
      let s;
      let n;
      let recursive;
      try {
        s = st(this, 'directory');
        if (arguments.length < 1) throw new TypeError("Failed to execute 'removeEntry': 1 argument required, but only 0 present.");
        n = checkName(String(name), 'removeEntry');
        recursive = !!dict(options, 'removeEntry').recursive;
      } catch (e) {
        return Promise.reject(e);
      }
      return hold([entryKey(s.root, s.path.concat([n]))], op(s, 'removeEntry', () => {
        unwrap(N.fs('remove', s.root, s.path, n, recursive));
      }));
    }
    resolve(possibleDescendant) {
      return later(() => {
        const s = st(this, 'directory');
        const d = possibleDescendant !== null && typeof possibleDescendant === 'object' ? S.get(possibleDescendant) : undefined;
        if (!d || !d.handle) throw new TypeError("Failed to execute 'resolve': parameter 1 is not of type 'FileSystemHandle'.");
        if (d.root !== s.root || d.path.length < s.path.length) return null;
        for (let i = 0; i < s.path.length; i++) if (s.path[i] !== d.path[i]) return null;
        return d.path.slice(s.path.length);
      });
    }
    entries() { return iterate(this, 'entries'); }
    keys() { return iterate(this, 'keys'); }
    values() { return iterate(this, 'values'); }
  }
  // Shared by getFileHandle and getDirectoryHandle.
  function child(h, name, options, kind, what) {
    let s;
    let n;
    let create;
    try {
      s = st(h, 'directory');
      n = checkName(String(name), what);
      create = !!dict(options, what).create;
    } catch (e) {
      return Promise.reject(e);
    }
    const make = () => {
      unwrap(N.fs('child', s.root, s.path, n, kind, create));
      const path = s.path.concat([n]);
      return kind === 'directory' ? makeDir(s.root, path, n) : makeFile(s.root, path, n);
    };
    if (s.root === 0) return later(make);
    return (async () => {
      if (create) {
        // Creating needs write access; finding does not.
        const r = N.fs('child', s.root, s.path, n, kind, false);
        if (!r[0]) {
          if (r[1] !== 'NotFoundError') throw fail(r[1], r[2]);
          await needWrite(s, what);
        }
      }
      return make();
    })();
  }
  Object.defineProperty(FileSystemDirectoryHandle.prototype, 'getFileHandle', {
    value: function getFileHandle(name, options) {
      if (arguments.length < 1) return Promise.reject(new TypeError("Failed to execute 'getFileHandle': 1 argument required, but only 0 present."));
      return child(this, name, options, 'file', 'getFileHandle');
    },
    writable: true, configurable: true, enumerable: true,
  });
  Object.defineProperty(FileSystemDirectoryHandle.prototype, 'getDirectoryHandle', {
    value: function getDirectoryHandle(name, options) {
      if (arguments.length < 1) return Promise.reject(new TypeError("Failed to execute 'getDirectoryHandle': 1 argument required, but only 0 present."));
      return child(this, name, options, 'directory', 'getDirectoryHandle');
    },
    writable: true, configurable: true, enumerable: true,
  });
  Object.defineProperty(FileSystemDirectoryHandle.prototype, Symbol.asyncIterator, {
    value: FileSystemDirectoryHandle.prototype.entries, writable: true, configurable: true,
  });
  tag(FileSystemDirectoryHandle, 'FileSystemDirectoryHandle');

  // ------------------------------------------------------------ writable streams

  class FileSystemWritableFileStream extends (G.WritableStream || Object) {
    constructor() { super(); illegal(); }
    write(data) {
      let w;
      try { w = this.getWriter(); } catch (e) { return Promise.reject(e); }
      try { return w.write(data); } finally { w.releaseLock(); }
    }
    seek(position) { return this.write({ type: 'seek', position }); }
    // (Tentative: https://github.com/whatwg/fs/pull/158.)
    get mode() { return st(this, 'wfs').mode; }
    truncate(size) { return this.write({ type: 'truncate', size }); }
  }
  tag(FileSystemWritableFileStream, 'FileSystemWritableFileStream');

  // https://fs.spec.whatwg.org/#write-a-chunk
  async function writeChunk(w, chunk) {
    let data = chunk;
    let position;
    const src = bufferSource(chunk);
    if (!src && !isBlob(chunk) && chunk !== null && typeof chunk === 'object') {
      // WriteParams.
      const type = chunk.type;
      if (type === undefined) throw new TypeError("Failed to execute 'write': required member type is undefined.");
      const t = enumValue(type, ['write', 'seek', 'truncate'], undefined, 'write');
      if (t === 'seek') {
        if (chunk.position === undefined || chunk.position === null) throw fail('SyntaxError', 'Invalid params passed. seek requires a position argument.');
        w.cursor = enforce(chunk.position, 'position');
        return;
      }
      if (t === 'truncate') {
        if (chunk.size === undefined || chunk.size === null) throw fail('SyntaxError', 'Invalid params passed. truncate requires a size argument.');
        const size = enforce(chunk.size, 'size');
        unwrap(N.fs('truncate', w.id, null, size));
        w.size = size;
        if (w.cursor > size) w.cursor = size;
        return;
      }
      if (chunk.data === undefined) throw fail('SyntaxError', 'Invalid params passed. write requires a data argument.');
      data = chunk.data;
      if (chunk.position !== undefined && chunk.position !== null) position = enforce(chunk.position, 'position');
    }
    if (data === null) throw new TypeError("Failed to execute 'write': Invalid data passed.");
    let bytes = bufferSource(data);
    if (!bytes) {
      if (isBlob(data)) {
        const buf = await data.arrayBuffer();
        bytes = [buf, 0, buf.byteLength];
      } else {
        const u8 = new TextEncoder().encode(String(data));
        bytes = [u8.buffer, u8.byteOffset, u8.byteLength];
      }
    }
    const at = position === undefined ? w.cursor : position;
    unwrap(N.fs('write', w.id, null, bytes[0], bytes[1], bytes[2], at));
    w.size = Math.max(w.size, at + bytes[2]);
    w.cursor = at + bytes[2];
  }

  function makeWritable(id, size, mode) {
    const w = { id, size, cursor: 0, done: false };
    const sink = {
      // A failed write errors the stream: its changes are dropped and the
      // lock released (the sink's abort is not called then).
      write(chunk) {
        return writeChunk(w, chunk).catch((e) => {
          if (!w.done) {
            w.done = true;
            N.fs('close', w.id, null, false);
          }
          throw e;
        });
      },
      close() {
        if (w.done) return undefined;
        w.done = true;
        unwrap(N.fs('close', w.id, null, true));
        return undefined;
      },
      abort() {
        if (!w.done) {
          w.done = true;
          N.fs('close', w.id, null, false);
        }
      },
    };
    const stream = Reflect.construct(G.WritableStream, [sink], FileSystemWritableFileStream);
    S.set(stream, { kind: 'wfs', mode });
    return stream;
  }

  // ------------------------------------------------------------ access handles

  const sah = (o) => {
    const s = st(o, 'sah');
    if (s.closed) throw fail('InvalidStateError', 'The access handle was closed.');
    return s;
  };
  const sahBuffer = (b, what) => {
    const src = bufferSource(b);
    if (!src) throw new TypeError(`Failed to execute '${what}' on 'FileSystemSyncAccessHandle': parameter 1 is not of type 'ArrayBuffer' or 'ArrayBufferView'.`);
    return src;
  };
  const noWrite = (s, what) => {
    if (s.mode === 'read-only') {
      throw fail('NoModificationAllowedError', `Failed to execute '${what}' on 'FileSystemSyncAccessHandle': The access handle was opened read-only.`);
    }
  };
  class FileSystemSyncAccessHandle {
    constructor() { illegal(); }
    read(buffer, options) {
      const [b, off, len] = sahBuffer(buffer, 'read');
      const o = dict(options, 'read');
      const s = sah(this);
      const at = o.at === undefined ? s.cursor : enforce(o.at, 'at');
      const n = unwrap(N.sahRead(s.id, b, off, len, at));
      s.cursor = at + n;
      return n;
    }
    write(buffer, options) {
      const [b, off, len] = sahBuffer(buffer, 'write');
      const o = dict(options, 'write');
      const s = sah(this);
      noWrite(s, 'write');
      const at = o.at === undefined ? s.cursor : enforce(o.at, 'at');
      const n = unwrap(N.sahWrite(s.id, b, off, len, at));
      s.cursor = at + n;
      return n;
    }
    truncate(newSize) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'truncate' on 'FileSystemSyncAccessHandle': 1 argument required, but only 0 present.");
      const size = enforce(newSize, 'newSize');
      const s = sah(this);
      noWrite(s, 'truncate');
      unwrap(N.sahTruncate(s.id, size));
      if (s.cursor > size) s.cursor = size;
    }
    getSize() { return unwrap(N.sahSize(sah(this).id)); }
    get mode() { return st(this, 'sah').mode; }
    flush() {
      const s = sah(this);
      noWrite(s, 'flush');
      unwrap(N.sahFlush(s.id));
    }
    close() {
      const s = st(this, 'sah');
      if (s.closed) return;
      s.closed = true;
      N.sahClose(s.id);
    }
  }
  tag(FileSystemSyncAccessHandle, 'FileSystemSyncAccessHandle');

  // Enumerable members, as WebIDL operations and attributes are.
  for (const C of [FileSystemHandle, FileSystemFileHandle, FileSystemDirectoryHandle,
    FileSystemWritableFileStream, FileSystemSyncAccessHandle]) {
    for (const k of Object.getOwnPropertyNames(C.prototype)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, k);
      d.enumerable = true;
      Object.defineProperty(C.prototype, k, d);
    }
  }

  global('FileSystemHandle', FileSystemHandle);
  global('FileSystemFileHandle', FileSystemFileHandle);
  global('FileSystemDirectoryHandle', FileSystemDirectoryHandle);
  global('FileSystemWritableFileStream', FileSystemWritableFileStream);
  if (typeof G.DedicatedWorkerGlobalScope === 'function' && G instanceof G.DedicatedWorkerGlobalScope) {
    global('FileSystemSyncAccessHandle', FileSystemSyncAccessHandle);
  }

  // ------------------------------------------------------------ pickers (windows)

  const WELL_KNOWN = ['desktop', 'documents', 'downloads', 'music', 'pictures', 'videos'];
  const TOKEN_CHARS = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  // https://wicg.github.io/file-system-access/#valid-suffix-code-point
  const validExtension = (e) => e.length >= 2 && e.length <= 16 && e[0] === '.' && !e.endsWith('.') &&
    /^[.A-Za-z0-9+]+$/.test(e);
  const validMime = (m) => {
    const t = m.replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
    const i = t.indexOf('/');
    if (i < 0) return false;
    const type = t.slice(0, i);
    const sub = t.slice(i + 1);
    return TOKEN_CHARS.test(type) && TOKEN_CHARS.test(sub);
  };
  const sequence = (v, what) => {
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError(`Failed to execute '${what}': The provided value cannot be converted to a sequence.`);
    }
    return Array.from(v);
  };
  // https://wicg.github.io/file-system-access/#process-accept-types
  function acceptTypes(o, what) {
    const out = [];
    const types = o.types === undefined ? [] : sequence(o.types, what);
    for (const t of types) {
      const d = dict(t, what);
      const description = d.description === undefined ? '' : String(d.description);
      const accept = [];
      if (d.accept !== undefined) {
        const rec = dict(d.accept, what);
        for (const mime of Object.keys(rec)) {
          if (!validMime(mime)) throw new TypeError(`Failed to execute '${what}': Invalid type: ${mime}`);
          accept.push(mime.trim());
          const v = rec[mime];
          const exts = typeof v === 'string' ? [v] : sequence(v, what).map(String);
          for (const e of exts) {
            if (!validExtension(e)) throw new TypeError(`Failed to execute '${what}': Invalid extension: ${e}`);
            accept.push(e);
          }
        }
      }
      out.push([description, accept]);
    }
    const acceptAll = !o.excludeAcceptAllOption;
    if (!acceptAll && out.every((t) => t[1].length === 0)) {
      throw new TypeError(`Failed to execute '${what}': Need at least one accepted type.`);
    }
    return { types: out, acceptAll };
  }
  // Common options: `id` and `startIn`.
  function commonOptions(o, what, out) {
    if (o.id !== undefined) {
      const id = String(o.id);
      if (id.length > 32 || !/^[A-Za-z0-9_-]*$/.test(id)) throw new TypeError(`Failed to execute '${what}': Invalid id.`);
      out.id = id;
    }
    let start = null;
    if (o.startIn !== undefined) {
      const h = o.startIn !== null && typeof o.startIn === 'object' ? S.get(o.startIn) : undefined;
      if (h && h.handle) {
        // A picked entry: its directory (a file's: its parent).
        if (h.root !== 0) start = [h.root, h.kind === 'file' ? h.path.slice(0, -1) : h.path, h.kind === 'file'];
      } else {
        const name = String(o.startIn);
        if (!WELL_KNOWN.includes(name)) throw new TypeError(`Failed to execute '${what}': Invalid startIn.`);
        out.startIn = name;
      }
    }
    return start;
  }
  function showPicker(kind, what, options, multiple) {
    return new Promise((resolve, reject) => {
      const o = dict(options, what);
      const out = {};
      if (kind !== 'directory') Object.assign(out, acceptTypes(o, what));
      if (kind === 'save' && o.suggestedName !== undefined && o.suggestedName !== null) out.suggestedName = String(o.suggestedName);
      if (kind === 'directory') out.write = enumValue(o.mode, ['read', 'readwrite'], 'read', what) === 'readwrite';
      const start = commonOptions(o, what, out);
      if (!N.pickAllowed()) throw fail('SecurityError', `Failed to execute '${what}': Cross origin sub frames aren't allowed to show a file picker.`);
      if (!N.activation(false)) throw fail('SecurityError', `Failed to execute '${what}': Must be handling a user gesture to show a file picker.`);
      const k = kind === 'open' && multiple ? 'open-multiple' : kind;
      const sent = N.pick(k, JSON.stringify(out), start ? start[0] : null, start ? start[1] : null, (json) => {
        let r;
        try { r = JSON.parse(String(json)); } catch (e) { r = { error: ['AbortError', 'The user aborted a request.'] }; }
        if (r.error) {
          reject(fail(String(r.error[0]), String(r.error[1])));
          return;
        }
        const handles = (r.entries || []).map((e) => (e.directory ? makeDir(e.grant, [], String(e.name)) : makeFile(e.grant, [], String(e.name))));
        if (handles.length === 0) {
          reject(fail('AbortError', 'The user aborted a request.'));
          return;
        }
        resolve(kind === 'open' ? handles : handles[0]);
      });
      if (!sent) reject(fail('AbortError', 'The user aborted a request.'));
    });
  }
  if (typeof G.document === 'object' && G.document !== null) {
    const def = (name, f) => Object.defineProperty(G, name, { value: f, writable: true, configurable: true, enumerable: true });
    def('showOpenFilePicker', function showOpenFilePicker(options) {
      return showPicker('open', 'showOpenFilePicker', options, !!(options && options.multiple));
    });
    def('showSaveFilePicker', function showSaveFilePicker(options) {
      return showPicker('save', 'showSaveFilePicker', options, false);
    });
    def('showDirectoryPicker', function showDirectoryPicker(options) {
      return showPicker('directory', 'showDirectoryPicker', options, false);
    });
    // Drag and drop: the entry of a dropped file or directory. Dropped
    // items carry no entry yet (the browser gives pages dropped files'
    // contents only), so this answers null.
    if (typeof G.DataTransferItem === 'function') {
      Object.defineProperty(G.DataTransferItem.prototype, 'getAsFileSystemHandle', {
        value: function getAsFileSystemHandle() {
          if (!(this instanceof G.DataTransferItem)) return Promise.reject(new TypeError('Illegal invocation'));
          return Promise.resolve(null);
        },
        writable: true, configurable: true, enumerable: true,
      });
    }
  }

  // The hook of storage.js (`getDirectory()`) and of the pickers.
  Object.defineProperty(G, '__rustomiumFs', {
    value: Object.freeze({
      root() {
        return later(() => {
          secure();
          if (!N.available()) throw fail('SecurityError', 'Storage is not available in this context.');
          unwrap(N.fs('resolve', 0, [], 'directory'));
          return makeDir(0, [], '');
        });
      },
      make(kind, root, name) {
        return kind === 'directory' ? makeDir(root, [], name) : makeFile(root, [], name);
      },
    }),
    configurable: true,
  });
  // The structured clone hook (frames.js, workers.js, storage.js): handles
  // are [Serializable] within their storage key; a handle of another
  // origin does not deserialize (and the service would refuse its grant).
  Object.defineProperty(G, '__rustomiumFsClone', {
    value: Object.freeze({
      serialize(v) {
        const s = v !== null && typeof v === 'object' ? S.get(v) : undefined;
        if (!s || !s.handle) return undefined;
        return JSON.stringify([s.kind, s.name, s.root, s.path, N.origin()]);
      },
      deserialize(text) {
        let r;
        try { r = JSON.parse(String(text)); } catch (e) { r = null; }
        if (!Array.isArray(r) || r.length !== 5 || typeof r[1] !== 'string' || typeof r[2] !== 'number' ||
          !Array.isArray(r[3]) || !r[3].every((n) => typeof n === 'string' && validName(n)) ||
          r[4] !== N.origin() || r[4] === 'null') {
          throw fail('DataCloneError', 'The FileSystemHandle cannot be deserialized here.');
        }
        return r[0] === 'directory' ? makeDir(r[2], r[3], r[1]) : makeFile(r[2], r[3], r[1]);
      },
    }),
    configurable: true,
  });
})
