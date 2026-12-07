// WebGL 1 and 2 (see webgl.rs and docs/design-webgl.md):
// WebGLRenderingContext, WebGL2RenderingContext, the WebGL object
// interfaces, WebGLActiveInfo, WebGLShaderPrecisionFormat,
// WebGLContextEvent and the extension objects. WebIDL conversion and the
// JS-visible objects live here; the GL state machine is native (`N`).
// https://registry.khronos.org/webgl/specs/latest/
(function (N) {
  'use strict';
  const G = globalThis;
  const KEY = Symbol('webgl');
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const [C1, C2] = N.constants();

  // ------------------------------------------------------------ WebIDL conversions
  const u32 = (v) => { const n = +v; return Number.isFinite(n) ? (Math.trunc(n) >>> 0) : 0; };
  const i32 = (v) => { const n = +v; return Number.isFinite(n) ? (Math.trunc(n) | 0) : 0; };
  // GLintptr / GLsizeiptr (long long).
  const i64 = (v) => { const n = +v; return Number.isFinite(n) ? Math.trunc(n) : 0; };
  const f32 = (v) => Math.fround(+v);
  const bool = (v) => !!v;
  const need = (args, n, method, iface) => {
    if (args.length < n) {
      throw new TypeError(`Failed to execute '${method}' on '${iface}': ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
    }
  };
  const isView = (v) => ArrayBuffer.isView(v);

  // ------------------------------------------------------------ objects
  const OBJ = new WeakMap(); // wrapper -> { st, id, kind, deleted }
  class WebGLObject { constructor() { illegal(); } }
  const kinds = {
    buffer: 'WebGLBuffer', texture: 'WebGLTexture', renderbuffer: 'WebGLRenderbuffer',
    framebuffer: 'WebGLFramebuffer', program: 'WebGLProgram', shader: 'WebGLShader',
    vertexArray: 'WebGLVertexArrayObject', sampler: 'WebGLSampler', query: 'WebGLQuery',
    sync: 'WebGLSync', transformFeedback: 'WebGLTransformFeedback',
  };
  const CLASSES = {};
  for (const [kind, name] of Object.entries(kinds)) {
    const C = { [name]: class extends WebGLObject { constructor() { illegal(); } } }[name];
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    CLASSES[kind] = C;
    global(name, C);
  }
  global('WebGLObject', WebGLObject);
  global('WebGLVertexArrayObjectOES', CLASSES.vertexArray);
  function wrap(st, kind, id) {
    if (!id) return null;
    let w = st.objects.get(id);
    if (w) return w;
    w = Object.create(CLASSES[kind].prototype);
    OBJ.set(w, { st, id, kind, deleted: false });
    st.objects.set(id, w);
    return w;
  }
  // What a create* call returns while the context is lost: a non-null
  // object that is already invalid (it belongs to no live context).
  function lostObject(kind) {
    const w = Object.create(CLASSES[kind].prototype);
    OBJ.set(w, { st: null, id: 0, kind, deleted: true });
    return w;
  }
  // An object argument: its id (0 for null). Objects of another context
  // are INVALID_OPERATION; deleted ones too (except where noted).
  function idOf(st, v, kind, method, allowDeleted) {
    if (v === null || v === undefined) return 0;
    const o = OBJ.get(v);
    if (!o || o.kind !== kind) {
      throw new TypeError(`Failed to execute '${method}': parameter is not of type '${kinds[kind]}'.`);
    }
    if (o.st !== st) { st.pendingError ||= 0x0502; return -1; }
    if (o.deleted && !allowDeleted) { st.pendingError ||= 0x0501; return -1; }
    return o.id;
  }

  class WebGLActiveInfo {
    constructor(key, name, size, type) { if (key !== KEY) illegal(); this._n = name; this._s = size; this._t = type; }
    get name() { return this._n; }
    get size() { return this._s; }
    get type() { return this._t; }
  }
  class WebGLShaderPrecisionFormat {
    constructor(key, a, b, p) { if (key !== KEY) illegal(); this._a = a; this._b = b; this._p = p; }
    get rangeMin() { return this._a; }
    get rangeMax() { return this._b; }
    get precision() { return this._p; }
  }
  class WebGLUniformLocation { constructor() { illegal(); } }
  const LOCS = new WeakMap();
  global('WebGLActiveInfo', WebGLActiveInfo);
  global('WebGLShaderPrecisionFormat', WebGLShaderPrecisionFormat);
  global('WebGLUniformLocation', WebGLUniformLocation);
  class WebGLContextEvent extends Event {
    constructor(type, init) {
      super(type, init);
      this._msg = init && init.statusMessage !== undefined ? String(init.statusMessage) : '';
    }
    get statusMessage() { return this._msg; }
  }
  global('WebGLContextEvent', WebGLContextEvent);

  // ------------------------------------------------------------ contexts
  const STATE = new WeakMap(); // context -> state
  function S(ctx) {
    const st = STATE.get(ctx);
    if (!st) throw new TypeError('Illegal invocation');
    return st;
  }
  // Converts a native getParameter-style result.
  function conv(st, r) {
    if (!Array.isArray(r)) return r;
    const tag = r[0];
    switch (tag) {
      case 'Int32Array': return new Int32Array(r.slice(1));
      case 'Uint32Array': return new Uint32Array(r.slice(1));
      case 'Float32Array': return new Float32Array(r.slice(1));
      case 'bools': return r.slice(1);
      case 'object': return wrap(st, r[1], r[2]);
      case 'objects': return r.slice(2).map((id) => wrap(st, r[1], id));
      default: return r;
    }
  }

  // The live (not lost) handle, or null after flushing a pending error.
  function live(st) {
    if (st.lost) return null;
    return st.h;
  }

  function fireLost(st) {
    if (st.lostFired) return;
    st.lostFired = true;
    st.lost = true;
    const ev = new WebGLContextEvent('webglcontextlost', { cancelable: true, statusMessage: '' });
    const canvas = st.canvas;
    if (canvas && canvas.dispatchEvent) {
      const notCanceled = canvas.dispatchEvent(ev);
      st.restorable = !notCanceled;
    }
  }

  // Bytes of an ArrayBufferView (or ArrayBuffer) with srcOffset/length in
  // elements (WebGL 2 overloads).
  function viewBytes(v, srcOffset, length) {
    if (v instanceof ArrayBuffer || (G.SharedArrayBuffer && v instanceof G.SharedArrayBuffer)) return [v, 0, v.byteLength];
    if (!isView(v)) throw new TypeError('parameter is not of type ArrayBufferView');
    const es = v.BYTES_PER_ELEMENT || 1;
    const off = srcOffset ? u32(srcOffset) : 0;
    const count = length ? u32(length) : (v.byteLength / es - off);
    return [v.buffer, v.byteOffset + off * es, Math.max(0, count) * es];
  }

  // The ArrayBufferView type a pixel `type` requires (WebGL 1 §5.14.8 /
  // WebGL 2 §3.7.6); a mismatch is INVALID_OPERATION.
  function viewTypeOk(v, type) {
    if (G.DataView && v instanceof G.DataView) return false;
    switch (type) {
      case 0x1401: return v instanceof Uint8Array || v instanceof Uint8ClampedArray;
      case 0x1400: return v instanceof Int8Array;
      case 0x1403: case 0x8363: case 0x8033: case 0x8034: case 0x140B: case 0x8D61: return v instanceof Uint16Array;
      case 0x1402: return v instanceof Int16Array;
      case 0x1405: case 0x8368: case 0x8C3B: case 0x8C3E: case 0x84FA: return v instanceof Uint32Array;
      case 0x1404: return v instanceof Int32Array;
      case 0x1406: return v instanceof Float32Array;
      default: return true; // The native side reports bad enums.
    }
  }

  // Typed array for uniform values: plain arrays are converted.
  function uniformBytes(v, Ctor, srcOffset, srcLength) {
    let a = v;
    if (!(a instanceof Ctor)) {
      if (isView(a) || a === null || typeof a !== 'object' || typeof a[Symbol.iterator] !== 'function') {
        if (!(a instanceof Float32Array || a instanceof Int32Array || a instanceof Uint32Array)) {
          if (a === null || typeof a !== 'object') throw new TypeError('parameter is not of type sequence');
        }
      }
      a = Ctor.from(a);
    }
    const off = srcOffset ? u32(srcOffset) : 0;
    const len = srcLength ? u32(srcLength) : a.length - off;
    return [a.buffer, a.byteOffset + off * 4, Math.max(0, len) * 4];
  }

  // Names passed to bindAttribLocation/get*Location: INVALID_VALUE when
  // too long or not made of GLSL ES characters.
  function validName(st, name) {
    const max = st.webgl2 ? 1024 : 256;
    if (name.length > max || !/^[\x09-\x0d\x20-\x7e]*$/.test(name) || /["$'@\\`]/.test(name)) {
      st.pendingError ||= 0x0501;
      return false;
    }
    return true;
  }

  function locOf(st, loc, method) {
    if (loc === null || loc === undefined) return null;
    const l = LOCS.get(loc);
    if (!l) throw new TypeError(`Failed to execute '${method}': parameter 1 is not of type 'WebGLUniformLocation'.`);
    if (l.st !== st) { st.pendingError ||= 0x0502; return false; }
    return l;
  }

  function uniformCall(ctx, method, loc, kind, comps, cols, rows, data) {
    const st = S(ctx);
    const h = live(st); if (!h) return;
    const l = locOf(st, loc, method);
    if (!l) return;
    N.uniform(h, l.p, l.link, l.u, l.e, kind, comps, cols, rows, data[0], data[1], data[2]);
  }

  const contextAttributes = (st) => Object.assign({}, st.attrs);

  // Image sources for texImage2D/texSubImage2D: [native, w, h, clean] via
  // the canvas prelude, or ImageData pixels.
  function texSource(st, src, method) {
    if (src === null || src === undefined) throw new TypeError(`Failed to execute '${method}': parameter is not of a valid image source type.`);
    if (G.ImageData && src instanceof G.ImageData) return { data: src.data, w: src.width, h: src.height };
    const B = G.__rustomiumCanvasBridge;
    if (!B) throw new TypeError(`Failed to execute '${method}': unsupported source.`);
    const info = B.source(src, method);
    if (!info) return null;
    if (info[3] === false) throw new DOMException('The image element contains cross-origin data, and may not be loaded.', 'SecurityError');
    return { native: info[0], w: info[1], h: info[2] };
  }

  function texImageSource(ctx, st, h, target, level, internal, format, type, src, sub, x, y, z, method) {
    const s = texSource(st, src, method);
    if (!s) return;
    if (s.data) {
      // ImageData: straight RGBA8, top row first.
      const d = s.data;
      N.texImageData(h, target, level, internal, format, type, d.buffer, d.byteOffset, d.byteLength, s.w, s.h, sub, x, y, z);
      return;
    }
    N.texImageSource(h, target, level, internal, format, type, s.native, sub, x, y, z);
  }

  // ------------------------------------------------------------ the shared methods
  const M = {
    get canvas() { return S(this).canvas; },
    get drawingBufferWidth() { const st = S(this); return st.lost ? 0 : N.size(st.h)[0]; },
    get drawingBufferHeight() { const st = S(this); return st.lost ? 0 : N.size(st.h)[1]; },
    get drawingBufferColorSpace() { return 'srgb'; },
    set drawingBufferColorSpace(v) {},
    get unpackColorSpace() { return 'srgb'; },
    set unpackColorSpace(v) {},
    getContextAttributes() { const st = S(this); return st.lost ? null : contextAttributes(st); },
    isContextLost() {
      const st = S(this);
      if (!st.lost && N.isLost(st.h)) fireLost(st);
      return st.lost;
    },
    getSupportedExtensions() { const st = S(this); return st.lost ? null : N.extensions(st.h); },
    getExtension(name) {
      const st = S(this);
      need(arguments, 1, 'getExtension', st.iface);
      if (st.lost) return null;
      const n = String(name);
      const key = n.toLowerCase();
      if (st.exts.has(key)) return st.exts.get(key);
      if (!N.enableExtension(st.h, n)) return null;
      const e = makeExtension(this, st, n);
      st.exts.set(key, e);
      return e;
    },
    getError() {
      const st = S(this);
      if (st.pendingError) { const e = st.pendingError; st.pendingError = 0; return e; }
      if (!st.lost && N.isLost(st.h)) { fireLost(st); }
      if (st.lost) {
        if (!st.lostReported) { st.lostReported = true; return 0x9242; }
        return 0;
      }
      return N.error(st.h);
    },
    flush() { const st = S(this); if (!st.lost) N.flush(st.h); },
    finish() { const st = S(this); if (!st.lost) N.flush(st.h); },
    makeXRCompatible() { return Promise.resolve(); },

    // ---- objects
    createBuffer() { return this._create('buffer'); },
    createTexture() { return this._create('texture'); },
    createRenderbuffer() { return this._create('renderbuffer'); },
    createFramebuffer() { return this._create('framebuffer'); },
    createProgram() { return this._create('program'); },
    createShader(type) {
      const st = S(this);
      need(arguments, 1, 'createShader', st.iface);
      if (st.lost) return lostObject('shader');
      return wrap(st, 'shader', N.createShader(st.h, u32(type)));
    },
    _create(kind) {
      const st = S(this);
      if (st.lost) return lostObject(kind);
      return wrap(st, kind, N.createObject(st.h, kind));
    },
    _delete(kind, v, method) {
      const st = S(this);
      if (st.lost || v === null || v === undefined) return;
      const id = idOf(st, v, kind, method, true);
      if (id <= 0) return;
      const o = OBJ.get(v);
      if (o.deleted) return;
      o.deleted = true;
      N.deleteObject(st.h, kind, id);
    },
    deleteBuffer(v) { this._delete('buffer', v, 'deleteBuffer'); },
    deleteTexture(v) { this._delete('texture', v, 'deleteTexture'); },
    deleteRenderbuffer(v) { this._delete('renderbuffer', v, 'deleteRenderbuffer'); },
    deleteFramebuffer(v) { this._delete('framebuffer', v, 'deleteFramebuffer'); },
    deleteProgram(v) { this._delete('program', v, 'deleteProgram'); },
    deleteShader(v) { this._delete('shader', v, 'deleteShader'); },
    _is(kind, v) {
      const st = S(this);
      if (st.lost || v === null || v === undefined) return false;
      const o = OBJ.get(v);
      if (!o || o.kind !== kind || o.st !== st || o.deleted) return false;
      return N.isObject(st.h, kind, o.id);
    },
    isBuffer(v) { return this._is('buffer', v); },
    isTexture(v) { return this._is('texture', v); },
    isRenderbuffer(v) { return this._is('renderbuffer', v); },
    isFramebuffer(v) { return this._is('framebuffer', v); },
    isProgram(v) { return this._is('program', v); },
    isShader(v) { return this._is('shader', v); },

    // ---- buffers
    bindBuffer(target, buffer) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, buffer, 'buffer', 'bindBuffer'); if (id < 0) return;
      N.bindBuffer(h, u32(target), id);
    },
    bufferData(target, data, usage, srcOffset, length) {
      const st = S(this);
      need(arguments, 3, 'bufferData', st.iface);
      const h = live(st); if (!h) return;
      if (data === null || data === undefined) { st.pendingError ||= 0x0501; return; }
      if (typeof data !== 'object') {
        N.bufferData(h, u32(target), null, 0, 0, i64(data), u32(usage));
        return;
      }
      const [b, o, l] = viewBytes(data, srcOffset, length);
      N.bufferData(h, u32(target), b, o, l, l, u32(usage));
    },
    bufferSubData(target, offset, data, srcOffset, length) {
      const st = S(this);
      need(arguments, 3, 'bufferSubData', st.iface);
      const h = live(st); if (!h) return;
      if (data === null) return;
      const [b, o, l] = viewBytes(data, srcOffset, length);
      N.bufferSubData(h, u32(target), i64(offset), b, o, l);
    },
    getBufferParameter(target, pname) { const st = S(this); return st.lost ? null : conv(st, N.getBufferParameter(st.h, u32(target), u32(pname))); },

    // ---- textures
    activeTexture(t) { const st = S(this); const h = live(st); if (h) N.activeTexture(h, u32(t)); },
    bindTexture(target, tex) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, tex, 'texture', 'bindTexture'); if (id < 0) return;
      N.bindTexture(h, u32(target), id);
    },
    texParameterf(target, pname, v) { const st = S(this); const h = live(st); if (h) N.texParameter(h, u32(target), u32(pname), i32(v), +v); },
    texParameteri(target, pname, v) { const st = S(this); const h = live(st); if (h) N.texParameter(h, u32(target), u32(pname), i32(v), i32(v)); },
    getTexParameter(target, pname) { const st = S(this); return st.lost ? null : conv(st, N.getTexParameter(st.h, u32(target), u32(pname))); },
    texImage2D(target, level, internal, a, b, c, d, e, f, g) {
      const st = S(this);
      const h = live(st); if (!h) return;
      if (arguments.length === 6) {
        // (target, level, internalformat, format, type, source)
        texImageSource(this, st, h, u32(target), i32(level), u32(internal), u32(a), u32(b), c, false, 0, 0, 0, 'texImage2D');
        return;
      }
      need(arguments, 9, 'texImage2D', st.iface);
      // (target, level, internalformat, width, height, border, format, type, pixels | offset [, srcOffset])
      const w = i32(a), hh = i32(b), border = i32(c), format = u32(d), type = u32(e);
      if (f === null || f === undefined) {
        N.texImage(h, u32(target), i32(level), u32(internal), w, hh, 1, border, format, type, null, 0, 0);
      } else if (typeof f === 'number') {
        st.pendingError ||= 0x0502; // PIXEL_UNPACK_BUFFER uploads are not supported
      } else if (isView(f)) {
        if (!viewTypeOk(f, type)) { st.pendingError ||= 0x0502; return; }
        const [buf, o, l] = viewBytes(f, g, 0);
        N.texImage(h, u32(target), i32(level), u32(internal), w, hh, 1, border, format, type, buf, o, l);
      } else {
        texImageSource(this, st, h, u32(target), i32(level), u32(internal), format, type, f, false, 0, 0, 0, 'texImage2D');
      }
    },
    texSubImage2D(target, level, x, y, a, b, c, d, e, f) {
      const st = S(this);
      const h = live(st); if (!h) return;
      if (arguments.length === 7) {
        // (target, level, x, y, format, type, source)
        texImageSource(this, st, h, u32(target), i32(level), 0, u32(a), u32(b), c, true, i32(x), i32(y), 0, 'texSubImage2D');
        return;
      }
      need(arguments, 9, 'texSubImage2D', st.iface);
      const w = i32(a), hh = i32(b), format = u32(c), type = u32(d);
      if (e === null || e === undefined) { st.pendingError ||= 0x0501; return; }
      if (isView(e)) {
        if (!viewTypeOk(e, type)) { st.pendingError ||= 0x0502; return; }
        const [buf, o, l] = viewBytes(e, f, 0);
        N.texSubImage(h, u32(target), i32(level), i32(x), i32(y), 0, w, hh, 1, format, type, buf, o, l);
      } else if (typeof e === 'number') {
        st.pendingError ||= 0x0502;
      } else {
        texImageSource(this, st, h, u32(target), i32(level), 0, format, type, e, true, i32(x), i32(y), 0, 'texSubImage2D');
      }
    },
    copyTexImage2D(target, level, internal, x, y, w, hh, border) {
      const st = S(this); const h = live(st); if (!h) return;
      if (i32(border) !== 0) { st.pendingError ||= 0x0501; return; }
      N.copyTexImage(h, u32(target), i32(level), u32(internal), 0, 0, i32(x), i32(y), i32(w), i32(hh), false);
    },
    copyTexSubImage2D(target, level, dx, dy, x, y, w, hh) {
      const st = S(this); const h = live(st); if (!h) return;
      N.copyTexImage(h, u32(target), i32(level), 0, i32(dx), i32(dy), i32(x), i32(y), i32(w), i32(hh), true);
    },
    compressedTexImage2D() { const st = S(this); st.pendingError ||= 0x0500; },
    compressedTexSubImage2D() { const st = S(this); st.pendingError ||= 0x0500; },
    generateMipmap(target) { const st = S(this); const h = live(st); if (h) N.generateMipmap(h, u32(target)); },

    // ---- renderbuffers / framebuffers
    bindRenderbuffer(target, rb) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, rb, 'renderbuffer', 'bindRenderbuffer'); if (id < 0) return;
      N.bindRenderbuffer(h, u32(target), id);
    },
    renderbufferStorage(target, internal, w, hh) { const st = S(this); const h = live(st); if (h) N.renderbufferStorage(h, u32(target), 0, u32(internal), i32(w), i32(hh)); },
    getRenderbufferParameter(target, pname) { const st = S(this); return st.lost ? null : conv(st, N.getRenderbufferParameter(st.h, u32(target), u32(pname))); },
    bindFramebuffer(target, fb) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, fb, 'framebuffer', 'bindFramebuffer'); if (id < 0) return;
      N.bindFramebuffer(h, u32(target), id);
    },
    framebufferTexture2D(target, attachment, textarget, tex, level) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, tex, 'texture', 'framebufferTexture2D'); if (id < 0) return;
      N.framebufferTexture(h, u32(target), u32(attachment), u32(textarget), id, i32(level), 0);
    },
    framebufferRenderbuffer(target, attachment, rbtarget, rb) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, rb, 'renderbuffer', 'framebufferRenderbuffer'); if (id < 0) return;
      N.framebufferRenderbuffer(h, u32(target), u32(attachment), u32(rbtarget), id);
    },
    checkFramebufferStatus(target) { const st = S(this); return st.lost ? 0x8CDD : N.checkFramebufferStatus(st.h, u32(target)); },
    getFramebufferAttachmentParameter(target, attachment, pname) {
      const st = S(this); return st.lost ? null : conv(st, N.getFramebufferAttachmentParameter(st.h, u32(target), u32(attachment), u32(pname)));
    },

    // ---- shaders and programs
    shaderSource(shader, src) {
      const st = S(this); const h = live(st); if (!h) return;
      need(arguments, 2, 'shaderSource', st.iface);
      const id = idOf(st, shader, 'shader', 'shaderSource'); if (id <= 0) { if (id === 0) st.pendingError ||= 0x0501; return; }
      N.shaderSource(h, id, String(src));
    },
    compileShader(shader) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, shader, 'shader', 'compileShader'); if (id > 0) N.compileShader(h, id);
    },
    getShaderParameter(shader, pname) {
      const st = S(this); if (st.lost) return null;
      const id = idOf(st, shader, 'shader', 'getShaderParameter', true); if (id <= 0) return null;
      return conv(st, N.getShaderParameter(st.h, id, u32(pname)));
    },
    getShaderInfoLog(shader) {
      const st = S(this); if (st.lost) return null;
      const id = idOf(st, shader, 'shader', 'getShaderInfoLog'); return id > 0 ? N.getShaderInfoLog(st.h, id) : null;
    },
    getShaderSource(shader) {
      const st = S(this); if (st.lost) return null;
      const id = idOf(st, shader, 'shader', 'getShaderSource'); return id > 0 ? N.getShaderSource(st.h, id) : null;
    },
    attachShader(program, shader) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'attachShader'); const s = idOf(st, shader, 'shader', 'attachShader');
      if (p > 0 && s > 0) N.attachShader(h, p, s);
    },
    detachShader(program, shader) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'detachShader'); const s = idOf(st, shader, 'shader', 'detachShader');
      if (p > 0 && s > 0) N.detachShader(h, p, s);
    },
    getAttachedShaders(program) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getAttachedShaders'); if (p <= 0) return null;
      const r = N.getAttachedShaders(st.h, p);
      return r ? r.map((id) => wrap(st, 'shader', id)) : null;
    },
    bindAttribLocation(program, index, name) {
      const st = S(this); const h = live(st); if (!h) return;
      const n = String(name);
      if (!validName(st, n)) return;
      const p = idOf(st, program, 'program', 'bindAttribLocation'); if (p > 0) N.bindAttribLocation(h, p, u32(index), n);
    },
    linkProgram(program) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'linkProgram'); if (p > 0) N.linkProgram(h, p);
    },
    useProgram(program) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'useProgram'); if (p >= 0) N.useProgram(h, p);
    },
    validateProgram(program) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'validateProgram'); if (p > 0) N.validateProgram(h, p);
    },
    getProgramParameter(program, pname) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getProgramParameter', true); if (p <= 0) return null;
      return conv(st, N.getProgramParameter(st.h, p, u32(pname)));
    },
    getProgramInfoLog(program) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getProgramInfoLog'); return p > 0 ? N.getProgramInfoLog(st.h, p) : null;
    },
    getAttribLocation(program, name) {
      const st = S(this); if (st.lost) return -1;
      const n = String(name);
      if (!validName(st, n)) return -1;
      const p = idOf(st, program, 'program', 'getAttribLocation'); return p > 0 ? N.getAttribLocation(st.h, p, n) : -1;
    },
    _active(program, index, uniform, method) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', method); if (p <= 0) return null;
      const r = N.getActive(st.h, p, u32(index), uniform);
      return r ? new WebGLActiveInfo(KEY, r[0], r[1], r[2]) : null;
    },
    getActiveAttrib(program, index) { return this._active(program, index, false, 'getActiveAttrib'); },
    getActiveUniform(program, index) { return this._active(program, index, true, 'getActiveUniform'); },
    getUniformLocation(program, name) {
      const st = S(this); if (st.lost) return null;
      need(arguments, 2, 'getUniformLocation', st.iface);
      const n = String(name);
      if (!validName(st, n)) return null;
      const p = idOf(st, program, 'program', 'getUniformLocation'); if (p <= 0) return null;
      const r = N.getUniformLocation(st.h, p, n);
      if (!r) return null;
      const loc = Object.create(WebGLUniformLocation.prototype);
      LOCS.set(loc, { st, p: r[0], link: r[1], u: r[2], e: r[3] });
      return loc;
    },
    getUniform(program, loc) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getUniform'); if (p <= 0) return null;
      const l = locOf(st, loc, 'getUniform'); if (!l) return null;
      const r = N.getUniform(st.h, p, l.link, l.u, l.e);
      if (!r) return null;
      const [, kind, scalar] = r;
      const vals = r.slice(3);
      if (kind === 'b') return scalar ? !!vals[0] : vals.map((x) => !!x);
      if (scalar) return vals[0];
      if (kind === 'i') return new Int32Array(vals);
      if (kind === 'u') return new Uint32Array(vals);
      return new Float32Array(vals);
    },

    // ---- vertex attributes
    enableVertexAttribArray(i) { const st = S(this); const h = live(st); if (h) N.enableVertexAttribArray(h, u32(i), true); },
    disableVertexAttribArray(i) { const st = S(this); const h = live(st); if (h) N.enableVertexAttribArray(h, u32(i), false); },
    vertexAttribPointer(i, size, type, normalized, stride, offset) {
      const st = S(this); const h = live(st); if (!h) return;
      need(arguments, 6, 'vertexAttribPointer', st.iface);
      N.vertexAttribPointer(h, u32(i), i32(size), u32(type), bool(normalized), i32(stride), i64(offset), false);
    },
    getVertexAttrib(i, pname) { const st = S(this); return st.lost ? null : conv(st, N.getVertexAttrib(st.h, u32(i), u32(pname))); },
    getVertexAttribOffset(i, pname) { const st = S(this); return st.lost ? 0 : N.getVertexAttribOffset(st.h, u32(i), u32(pname)); },
    vertexAttrib1f(i, x) { this._va(i, 0, [x, 0, 0, 1]); },
    vertexAttrib2f(i, x, y) { this._va(i, 0, [x, y, 0, 1]); },
    vertexAttrib3f(i, x, y, z) { this._va(i, 0, [x, y, z, 1]); },
    vertexAttrib4f(i, x, y, z, w) { this._va(i, 0, [x, y, z, w]); },
    vertexAttrib1fv(i, v) { this._va(i, 0, [v[0], 0, 0, 1], v, 1); },
    vertexAttrib2fv(i, v) { this._va(i, 0, [v[0], v[1], 0, 1], v, 2); },
    vertexAttrib3fv(i, v) { this._va(i, 0, [v[0], v[1], v[2], 1], v, 3); },
    vertexAttrib4fv(i, v) { this._va(i, 0, [v[0], v[1], v[2], v[3]], v, 4); },
    _va(i, kind, vals, src, n) {
      const st = S(this); const h = live(st); if (!h) return;
      if (src && (src.length === undefined || src.length < n)) { st.pendingError ||= 0x0501; return; }
      N.vertexAttrib(h, u32(i), kind, +vals[0], +vals[1], +vals[2], +vals[3]);
    },

    // ---- fixed-function state
    enable(cap) { const st = S(this); const h = live(st); if (h) N.enable(h, u32(cap), true); },
    disable(cap) { const st = S(this); const h = live(st); if (h) N.enable(h, u32(cap), false); },
    isEnabled(cap) { const st = S(this); return st.lost ? false : N.isEnabled(st.h, u32(cap)); },
    blendEquation(m) { const st = S(this); const h = live(st); if (h) N.blendEquation(h, u32(m), u32(m)); },
    blendEquationSeparate(a, b) { const st = S(this); const h = live(st); if (h) N.blendEquation(h, u32(a), u32(b)); },
    blendFunc(s, d) { const st = S(this); const h = live(st); if (h) N.blendFunc(h, u32(s), u32(d), u32(s), u32(d)); },
    blendFuncSeparate(a, b, c, d) { const st = S(this); const h = live(st); if (h) N.blendFunc(h, u32(a), u32(b), u32(c), u32(d)); },
    blendColor(r, g, b, a) { const st = S(this); const h = live(st); if (h) N.blendColor(h, f32(r), f32(g), f32(b), f32(a)); },
    colorMask(r, g, b, a) { const st = S(this); const h = live(st); if (h) N.colorMask(h, bool(r), bool(g), bool(b), bool(a)); },
    depthFunc(f) { const st = S(this); const h = live(st); if (h) N.depthFunc(h, u32(f)); },
    depthMask(m) { const st = S(this); const h = live(st); if (h) N.depthMask(h, bool(m)); },
    depthRange(n, f) { const st = S(this); const h = live(st); if (h) N.depthRange(h, f32(n), f32(f)); },
    stencilFunc(f, r, m) { const st = S(this); const h = live(st); if (h) N.stencilFunc(h, 0x0408, u32(f), i32(r), u32(m)); },
    stencilFuncSeparate(face, f, r, m) { const st = S(this); const h = live(st); if (h) N.stencilFunc(h, u32(face), u32(f), i32(r), u32(m)); },
    stencilOp(a, b, c) { const st = S(this); const h = live(st); if (h) N.stencilOp(h, 0x0408, u32(a), u32(b), u32(c)); },
    stencilOpSeparate(face, a, b, c) { const st = S(this); const h = live(st); if (h) N.stencilOp(h, u32(face), u32(a), u32(b), u32(c)); },
    stencilMask(m) { const st = S(this); const h = live(st); if (h) N.stencilMask(h, 0x0408, u32(m)); },
    stencilMaskSeparate(face, m) { const st = S(this); const h = live(st); if (h) N.stencilMask(h, u32(face), u32(m)); },
    clearColor(r, g, b, a) { const st = S(this); const h = live(st); if (h) N.clearColor(h, f32(r), f32(g), f32(b), f32(a)); },
    clearDepth(d) { const st = S(this); const h = live(st); if (h) N.clearDepth(h, f32(d)); },
    clearStencil(s) { const st = S(this); const h = live(st); if (h) N.clearStencil(h, i32(s)); },
    cullFace(m) { const st = S(this); const h = live(st); if (h) N.cullFace(h, u32(m)); },
    frontFace(m) { const st = S(this); const h = live(st); if (h) N.frontFace(h, u32(m)); },
    lineWidth(w) { const st = S(this); const h = live(st); if (h) N.lineWidth(h, f32(w)); },
    polygonOffset(f, u) { const st = S(this); const h = live(st); if (h) N.polygonOffset(h, f32(f), f32(u)); },
    scissor(x, y, w, hh) { const st = S(this); const h = live(st); if (h) N.scissor(h, i32(x), i32(y), i32(w), i32(hh)); },
    viewport(x, y, w, hh) { const st = S(this); const h = live(st); if (h) N.viewport(h, i32(x), i32(y), i32(w), i32(hh)); },
    sampleCoverage(v, inv) { const st = S(this); const h = live(st); if (h) N.sampleCoverage(h, f32(v), bool(inv)); },
    hint(t, m) { const st = S(this); const h = live(st); if (h) N.hint(h, u32(t), u32(m)); },
    pixelStorei(p, v) {
      const st = S(this); const h = live(st); if (!h) return;
      N.pixelStore(h, u32(p), typeof v === 'boolean' ? (v ? 1 : 0) : i32(v));
    },

    // ---- drawing
    clear(mask) { const st = S(this); const h = live(st); if (h) N.clear(h, u32(mask)); },
    drawArrays(mode, first, count) {
      const st = S(this); const h = live(st); if (!h) return;
      N.drawArrays(h, u32(mode), i32(first), i32(count), 1);
    },
    drawElements(mode, count, type, offset) {
      const st = S(this); const h = live(st); if (!h) return;
      N.drawElements(h, u32(mode), i32(count), u32(type), i64(offset), 1);
    },
    readPixels(x, y, w, hh, format, type, dst, dstOffset) {
      const st = S(this); const h = live(st); if (!h) return;
      need(arguments, 7, 'readPixels', st.iface);
      if (dst === null || typeof dst === 'number') { st.pendingError ||= dst === null ? 0x0501 : 0x0502; return; }
      if (!isView(dst)) throw new TypeError("Failed to execute 'readPixels': parameter 7 is not of type 'ArrayBufferView'.");
      if (!viewTypeOk(dst, u32(type))) { st.pendingError ||= 0x0502; return; }
      const r = N.readPixels(h, i32(x), i32(y), i32(w), i32(hh), u32(format), u32(type));
      if (!r) return;
      const off = dstOffset ? u32(dstOffset) * (dst.BYTES_PER_ELEMENT || 1) : 0;
      const bytes = new Uint8Array(r);
      if (off + bytes.length > dst.byteLength) { st.pendingError ||= 0x0502; return; }
      new Uint8Array(dst.buffer, dst.byteOffset + off, bytes.length).set(bytes);
    },
    getParameter(pname) {
      const st = S(this);
      need(arguments, 1, 'getParameter', st.iface);
      if (st.lost) return null;
      return conv(st, N.getParameter(st.h, u32(pname)));
    },
    getShaderPrecisionFormat(shader, precision) {
      const st = S(this); if (st.lost) return null;
      const r = N.shaderPrecision(st.h, u32(shader), u32(precision));
      return r ? new WebGLShaderPrecisionFormat(KEY, r[0], r[1], r[2]) : null;
    },
  };

  // Uniform setters (WebGL 1 forms; WebGL 2 adds srcOffset/srcLength).
  for (const n of [1, 2, 3, 4]) {
    M[`uniform${n}f`] = function (loc, ...v) { uniformCall(this, `uniform${n}f`, loc, 0, n, 0, 0, uniformBytes(v.slice(0, n), Float32Array)); };
    M[`uniform${n}i`] = function (loc, ...v) { uniformCall(this, `uniform${n}i`, loc, 1, n, 0, 0, uniformBytes(v.slice(0, n).map(i32), Int32Array)); };
    M[`uniform${n}fv`] = function (loc, v, so, sl) { uniformCall(this, `uniform${n}fv`, loc, 0, n, 0, 0, uniformBytes(v, Float32Array, so, sl)); };
    M[`uniform${n}iv`] = function (loc, v, so, sl) { uniformCall(this, `uniform${n}iv`, loc, 1, n, 0, 0, uniformBytes(v, Int32Array, so, sl)); };
  }
  for (const [c, r] of [[2, 2], [3, 3], [4, 4]]) {
    M[`uniformMatrix${c}fv`] = function (loc, transpose, v, so, sl) {
      const st = S(this);
      if (transpose && !st.webgl2) { st.pendingError ||= 0x0501; return; }
      let data = uniformBytes(v, Float32Array, so, sl);
      if (transpose) data = transposeMat(data, c, r);
      uniformCall(this, `uniformMatrix${c}fv`, loc, 0, 0, c, r, data);
    };
  }
  function transposeMat([buf, off, len], c, r) {
    const src = new Float32Array(buf, off, len / 4);
    const out = new Float32Array(src.length);
    const n = c * r;
    for (let m = 0; m + n <= src.length; m += n) {
      for (let i = 0; i < c; i++) for (let j = 0; j < r; j++) out[m + i * r + j] = src[m + j * c + i];
    }
    return [out.buffer, 0, out.byteLength];
  }

  // ---- WebGL 2 only
  const M2 = {
    copyBufferSubData(r, w, ro, wo, size) { const st = S(this); const h = live(st); if (h) N.copyBufferSubData(h, u32(r), u32(w), i64(ro), i64(wo), i64(size)); },
    getBufferSubData(target, offset, dst, dstOffset, length) {
      const st = S(this); const h = live(st); if (!h) return;
      if (!isView(dst)) throw new TypeError("Failed to execute 'getBufferSubData': parameter 3 is not of type 'ArrayBufferView'.");
      const es = dst.BYTES_PER_ELEMENT || 1;
      const doff = dstOffset ? u32(dstOffset) : 0;
      const len = (length ? u32(length) : dst.byteLength / es - doff) * es;
      const r = N.getBufferSubData(h, u32(target), i64(offset), len);
      if (r) new Uint8Array(dst.buffer, dst.byteOffset + doff * es, len).set(new Uint8Array(r));
    },
    blitFramebuffer(a, b, c, d, e, f, g, hh, mask, filter) {
      const st = S(this); const h = live(st); if (!h) return;
      N.blitFramebuffer(h, i32(a), i32(b), i32(c), i32(d), i32(e), i32(f), i32(g), i32(hh), u32(mask), u32(filter));
    },
    framebufferTextureLayer(target, attachment, tex, level, layer) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, tex, 'texture', 'framebufferTextureLayer'); if (id < 0) return;
      // Textarget 0: the texture's own (3D or 2D array) target.
      N.framebufferTexture(h, u32(target), u32(attachment), id ? 0 : 0x0DE1, id, i32(level), i32(layer));
    },
    invalidateFramebuffer() {},
    invalidateSubFramebuffer() {},
    readBuffer(src) { const st = S(this); const h = live(st); if (h) N.readBuffer(h, u32(src)); },
    getInternalformatParameter(target, internal, pname) {
      if (u32(pname) === 0x80A9) return new Int32Array([4]); // SAMPLES
      return null;
    },
    renderbufferStorageMultisample(target, samples, internal, w, hh) {
      const st = S(this); const h = live(st); if (h) N.renderbufferStorage(h, u32(target), i32(samples), u32(internal), i32(w), i32(hh));
    },
    texStorage2D(target, levels, internal, w, hh) { const st = S(this); const h = live(st); if (h) N.texStorage(h, u32(target), i32(levels), u32(internal), i32(w), i32(hh), 1); },
    texStorage3D(target, levels, internal, w, hh, d) { const st = S(this); const h = live(st); if (h) N.texStorage(h, u32(target), i32(levels), u32(internal), i32(w), i32(hh), i32(d)); },
    texImage3D(target, level, internal, w, hh, d, border, format, type, src, srcOffset) {
      const st = S(this); const h = live(st); if (!h) return;
      if (src === null || src === undefined) {
        N.texImage(h, u32(target), i32(level), u32(internal), i32(w), i32(hh), i32(d), i32(border), u32(format), u32(type), null, 0, 0);
      } else if (isView(src)) {
        const [b, o, l] = viewBytes(src, srcOffset, 0);
        N.texImage(h, u32(target), i32(level), u32(internal), i32(w), i32(hh), i32(d), i32(border), u32(format), u32(type), b, o, l);
      } else {
        st.pendingError ||= 0x0502;
      }
    },
    texSubImage3D(target, level, x, y, z, w, hh, d, format, type, src, srcOffset) {
      const st = S(this); const h = live(st); if (!h) return;
      if (isView(src)) {
        const [b, o, l] = viewBytes(src, srcOffset, 0);
        N.texSubImage(h, u32(target), i32(level), i32(x), i32(y), i32(z), i32(w), i32(hh), i32(d), u32(format), u32(type), b, o, l);
      } else if (src !== null && src !== undefined && typeof src === 'object') {
        texImageSource(this, st, h, u32(target), i32(level), 0, u32(format), u32(type), src, true, i32(x), i32(y), i32(z), 'texSubImage3D');
      } else {
        st.pendingError ||= 0x0502;
      }
    },
    copyTexSubImage3D() { const st = S(this); st.pendingError ||= 0x0502; },
    compressedTexImage3D() { const st = S(this); st.pendingError ||= 0x0500; },
    compressedTexSubImage3D() { const st = S(this); st.pendingError ||= 0x0500; },
    getFragDataLocation(program, name) {
      const st = S(this); if (st.lost) return -1;
      const p = idOf(st, program, 'program', 'getFragDataLocation'); return p > 0 ? N.getFragDataLocation(st.h, p, String(name)) : -1;
    },
    vertexAttribIPointer(i, size, type, stride, offset) {
      const st = S(this); const h = live(st); if (h) N.vertexAttribPointer(h, u32(i), i32(size), u32(type), false, i32(stride), i64(offset), true);
    },
    vertexAttribI4i(i, x, y, z, w) { this._va(i, 1, [i32(x), i32(y), i32(z), i32(w)]); },
    vertexAttribI4ui(i, x, y, z, w) { this._va(i, 2, [u32(x), u32(y), u32(z), u32(w)]); },
    vertexAttribI4iv(i, v) { this._va(i, 1, [i32(v[0]), i32(v[1]), i32(v[2]), i32(v[3])], v, 4); },
    vertexAttribI4uiv(i, v) { this._va(i, 2, [u32(v[0]), u32(v[1]), u32(v[2]), u32(v[3])], v, 4); },
    vertexAttribDivisor(i, d) { const st = S(this); const h = live(st); if (h) N.vertexAttribDivisor(h, u32(i), u32(d)); },
    drawArraysInstanced(mode, first, count, inst) { const st = S(this); const h = live(st); if (h) N.drawArrays(h, u32(mode), i32(first), i32(count), i32(inst)); },
    drawElementsInstanced(mode, count, type, offset, inst) { const st = S(this); const h = live(st); if (h) N.drawElements(h, u32(mode), i32(count), u32(type), i64(offset), i32(inst)); },
    drawRangeElements(mode, start, end, count, type, offset) { const st = S(this); const h = live(st); if (h) N.drawElements(h, u32(mode), i32(count), u32(type), i64(offset), 1); },
    drawBuffers(bufs) {
      const st = S(this); const h = live(st); if (!h) return;
      const list = Array.from(bufs, u32);
      N.drawBuffers(h, ...list);
    },
    clearBufferfv(buffer, drawbuffer, values, srcOffset) { this._clearBuffer(buffer, drawbuffer, values, srcOffset); },
    clearBufferiv(buffer, drawbuffer, values, srcOffset) { this._clearBuffer(buffer, drawbuffer, values, srcOffset); },
    clearBufferuiv(buffer, drawbuffer, values, srcOffset) { this._clearBuffer(buffer, drawbuffer, values, srcOffset); },
    clearBufferfi(buffer, drawbuffer, depth, stencil) {
      const st = S(this); const h = live(st); if (!h) return;
      const saveD = N.getParameter(h, 0x0B73), saveS = N.getParameter(h, 0x0B91);
      N.clearDepth(h, f32(depth)); N.clearStencil(h, i32(stencil));
      N.clear(h, 0x100 | 0x400);
      N.clearDepth(h, saveD); N.clearStencil(h, saveS);
    },
    _clearBuffer(buffer, drawbuffer, values, srcOffset) {
      const st = S(this); const h = live(st); if (!h) return;
      const off = srcOffset ? u32(srcOffset) : 0;
      const v = Array.from(values).slice(off);
      const b = u32(buffer);
      if (b === 0x1800) { // COLOR
        const save = N.getParameter(h, 0x0C22);
        N.clearColor(h, +v[0], +v[1], +v[2], +v[3]);
        N.clear(h, 0x4000);
        N.clearColor(h, save[1], save[2], save[3], save[4]);
      } else if (b === 0x1801) { // DEPTH
        const save = N.getParameter(h, 0x0B73);
        N.clearDepth(h, +v[0]); N.clear(h, 0x100); N.clearDepth(h, save);
      } else if (b === 0x1802) { // STENCIL
        const save = N.getParameter(h, 0x0B91);
        N.clearStencil(h, i32(v[0])); N.clear(h, 0x400); N.clearStencil(h, save);
      } else {
        st.pendingError ||= 0x0500;
      }
    },
    createQuery() { return this._create('query'); },
    deleteQuery(q) { this._delete('query', q, 'deleteQuery'); },
    isQuery(q) { return this._is('query', q); },
    beginQuery(target, q) { const st = S(this); st.activeQuery = q; },
    endQuery(target) { const st = S(this); st.activeQuery = null; },
    getQuery(target, pname) { const st = S(this); return st.activeQuery || null; },
    getQueryParameter(q, pname) { return u32(pname) === 0x8867 ? true : 0; },
    createSampler() { return this._create('sampler'); },
    deleteSampler(s) { this._delete('sampler', s, 'deleteSampler'); },
    isSampler(s) { return this._is('sampler', s); },
    bindSampler(unit, s) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, s, 'sampler', 'bindSampler'); if (id >= 0) N.bindSampler(h, u32(unit), id);
    },
    samplerParameteri(s, pname, v) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, s, 'sampler', 'samplerParameteri'); if (id > 0) N.samplerParameter(h, id, u32(pname), i32(v), i32(v));
    },
    samplerParameterf(s, pname, v) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, s, 'sampler', 'samplerParameterf'); if (id > 0) N.samplerParameter(h, id, u32(pname), i32(v), +v);
    },
    getSamplerParameter(s, pname) {
      const st = S(this); if (st.lost) return null;
      const id = idOf(st, s, 'sampler', 'getSamplerParameter'); return id > 0 ? conv(st, N.getSamplerParameter(st.h, id, u32(pname))) : null;
    },
    fenceSync(condition, flags) {
      const st = S(this); if (st.lost) return null;
      const s = Object.create(CLASSES.sync.prototype);
      OBJ.set(s, { st, id: -1, kind: 'sync', deleted: false });
      return s;
    },
    isSync(s) { const o = OBJ.get(s); return !!o && o.kind === 'sync' && !o.deleted; },
    deleteSync(s) { const o = OBJ.get(s); if (o) o.deleted = true; },
    clientWaitSync(s, flags, timeout) { const st = S(this); if (!st.lost) N.flush(st.h); return 0x911A; },
    waitSync() {},
    getSyncParameter(s, pname) {
      switch (u32(pname)) {
        case 0x9112: return 0x9116; // OBJECT_TYPE: SYNC_FENCE
        case 0x9114: return 0x9119; // SYNC_STATUS: SIGNALED
        case 0x9113: return 0x9117; // SYNC_CONDITION
        case 0x9115: return 0;
        default: return null;
      }
    },
    createTransformFeedback() {
      const st = S(this); if (st.lost) return lostObject('transformFeedback');
      const t = Object.create(CLASSES.transformFeedback.prototype);
      OBJ.set(t, { st, id: -1, kind: 'transformFeedback', deleted: false });
      return t;
    },
    deleteTransformFeedback(t) { const o = OBJ.get(t); if (o) o.deleted = true; },
    isTransformFeedback(t) { const o = OBJ.get(t); return !!o && o.kind === 'transformFeedback' && !o.deleted; },
    bindTransformFeedback() {},
    beginTransformFeedback() { const st = S(this); st.pendingError ||= 0x0502; },
    endTransformFeedback() {},
    pauseTransformFeedback() {},
    resumeTransformFeedback() {},
    transformFeedbackVaryings() {},
    getTransformFeedbackVarying() { return null; },
    bindBufferBase(target, index, buffer) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, buffer, 'buffer', 'bindBufferBase'); if (id < 0) return;
      N.bindBufferRange(h, u32(target), u32(index), id, 0, 0, false);
    },
    bindBufferRange(target, index, buffer, offset, size) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, buffer, 'buffer', 'bindBufferRange'); if (id < 0) return;
      N.bindBufferRange(h, u32(target), u32(index), id, i64(offset), i64(size), true);
    },
    getIndexedParameter(target, index) {
      const st = S(this); if (st.lost) return null;
      return conv(st, N.getIndexedParameter(st.h, u32(target), u32(index)));
    },
    getUniformIndices(program, names) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getUniformIndices'); if (p <= 0) return null;
      return N.getUniformIndices(st.h, p, ...Array.from(names, String));
    },
    getActiveUniforms(program, indices, pname) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getActiveUniforms'); if (p <= 0) return null;
      const r = conv(st, N.getActiveUniforms(st.h, p, u32(pname), ...Array.from(indices, u32)));
      return r === null ? null : Array.from(r);
    },
    getUniformBlockIndex(program, name) {
      const st = S(this); if (st.lost) return 0xFFFFFFFF;
      const p = idOf(st, program, 'program', 'getUniformBlockIndex'); if (p <= 0) return 0xFFFFFFFF;
      return N.getUniformBlockIndex(st.h, p, String(name));
    },
    getActiveUniformBlockParameter(program, index, pname) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getActiveUniformBlockParameter'); if (p <= 0) return null;
      return conv(st, N.getActiveUniformBlockParameter(st.h, p, u32(index), u32(pname)));
    },
    getActiveUniformBlockName(program, index) {
      const st = S(this); if (st.lost) return null;
      const p = idOf(st, program, 'program', 'getActiveUniformBlockName'); if (p <= 0) return null;
      return N.getActiveUniformBlockName(st.h, p, u32(index));
    },
    uniformBlockBinding(program, index, binding) {
      const st = S(this); const h = live(st); if (!h) return;
      const p = idOf(st, program, 'program', 'uniformBlockBinding'); if (p > 0) N.uniformBlockBinding(h, p, u32(index), u32(binding));
    },
    createVertexArray() { return this._create('vertexArray'); },
    deleteVertexArray(v) { this._delete('vertexArray', v, 'deleteVertexArray'); },
    isVertexArray(v) { return this._is('vertexArray', v); },
    bindVertexArray(v) {
      const st = S(this); const h = live(st); if (!h) return;
      const id = idOf(st, v, 'vertexArray', 'bindVertexArray'); if (id >= 0) N.bindVertexArray(h, id);
    },
  };
  for (const n of [1, 2, 3, 4]) {
    M2[`uniform${n}ui`] = function (loc, ...v) { uniformCall(this, `uniform${n}ui`, loc, 2, n, 0, 0, uniformBytes(v.slice(0, n).map(u32), Uint32Array)); };
    M2[`uniform${n}uiv`] = function (loc, v, so, sl) { uniformCall(this, `uniform${n}uiv`, loc, 2, n, 0, 0, uniformBytes(v, Uint32Array, so, sl)); };
  }
  for (const [c, r] of [[2, 3], [2, 4], [3, 2], [3, 4], [4, 2], [4, 3]]) {
    M2[`uniformMatrix${c}x${r}fv`] = function (loc, transpose, v, so, sl) {
      let data = uniformBytes(v, Float32Array, so, sl);
      if (transpose) data = transposeMat(data, c, r);
      uniformCall(this, `uniformMatrix${c}x${r}fv`, loc, 0, 0, c, r, data);
    };
  }

  function defineContext(name, webgl2) {
    const C = { [name]: class { constructor() { illegal(); } } }[name];
    const P = C.prototype;
    const install = (src) => {
      for (const k of Object.getOwnPropertyNames(src)) {
        const d = Object.getOwnPropertyDescriptor(src, k);
        d.enumerable = !k.startsWith('_');
        d.configurable = true;
        if ('value' in d) d.writable = true;
        Object.defineProperty(P, k, d);
      }
    };
    install(M);
    if (webgl2) install(M2);
    for (const table of webgl2 ? [C1, C2] : [C1]) {
      for (const [k, v] of table) {
        Object.defineProperty(P, k, { value: v, enumerable: true });
        Object.defineProperty(C, k, { value: v, enumerable: true });
      }
    }
    Object.defineProperty(P, Symbol.toStringTag, { value: name, configurable: true });
    global(name, C);
    return C;
  }
  const WebGLRenderingContext = defineContext('WebGLRenderingContext', false);
  const WebGL2RenderingContext = defineContext('WebGL2RenderingContext', true);

  // ------------------------------------------------------------ extensions
  function makeExtension(ctx, st, name) {
    const e = {};
    const k = (v) => ({ value: v, enumerable: true });
    switch (name.toLowerCase()) {
      case 'angle_instanced_arrays':
        Object.defineProperty(e, 'VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE', k(0x88FE));
        e.drawArraysInstancedANGLE = (m, f, c, n) => { if (!st.lost) N.drawArrays(st.h, u32(m), i32(f), i32(c), i32(n)); };
        e.drawElementsInstancedANGLE = (m, c, t, o, n) => { if (!st.lost) N.drawElements(st.h, u32(m), i32(c), u32(t), i64(o), i32(n)); };
        e.vertexAttribDivisorANGLE = (i, d) => { if (!st.lost) N.vertexAttribDivisor(st.h, u32(i), u32(d)); };
        break;
      case 'oes_vertex_array_object':
        Object.defineProperty(e, 'VERTEX_ARRAY_BINDING_OES', k(0x85B5));
        e.createVertexArrayOES = () => ctx._create('vertexArray');
        e.deleteVertexArrayOES = (v) => ctx._delete('vertexArray', v, 'deleteVertexArrayOES');
        e.isVertexArrayOES = (v) => ctx._is('vertexArray', v);
        e.bindVertexArrayOES = (v) => {
          if (st.lost) return;
          const id = idOf(st, v, 'vertexArray', 'bindVertexArrayOES'); if (id >= 0) N.bindVertexArray(st.h, id);
        };
        break;
      case 'webgl_lose_context':
        e.loseContext = () => {
          if (st.lost) { st.pendingError ||= 0x0502; return; }
          N.lose(st.h);
          st.lostByExt = true;
          setTimeout(() => fireLost(st), 0);
          st.lost = true;
        };
        e.restoreContext = () => {
          if (!st.lostByExt || !st.lostFired) { st.pendingError ||= 0x0502; return; }
          if (!st.restorable) { st.pendingError ||= 0x0502; return; }
          // A second call before the restore happens does nothing.
          if (st.restoring) return;
          st.restoring = true;
          setTimeout(() => {
            st.restoring = false;
            const nh = N.create(st.paint || st.canvas, st.webgl2, ...attrArgs(st.attrs), ...canvasSize(st.canvas), st.offscreen, st.link);
            if (typeof nh === 'string') return;
            noteEvictions();
            st.h = nh; st.lost = false; st.lostFired = false; st.lostByExt = false; st.lostReported = false;
            // Objects of the lost context belong to no context now.
            for (const w of st.objects.values()) { const o = OBJ.get(w); if (o) { o.st = null; o.deleted = true; } }
            st.objects = new Map();
            // Extensions must be enabled again, except WEBGL_lose_context,
            // whose object stays the same (its methods use the new context).
            const lose = st.exts.get('webgl_lose_context');
            st.exts = new Map();
            if (lose && N.enableExtension(nh, 'WEBGL_lose_context')) st.exts.set('webgl_lose_context', lose);
            if (typeof G.WeakRef === 'function') LIVE.push(new G.WeakRef(st));
            if (st.canvas && st.canvas.dispatchEvent) st.canvas.dispatchEvent(new WebGLContextEvent('webglcontextrestored', { statusMessage: '' }));
          }, 0);
        };
        break;
      case 'webgl_debug_renderer_info':
        Object.defineProperty(e, 'UNMASKED_VENDOR_WEBGL', k(0x9245));
        Object.defineProperty(e, 'UNMASKED_RENDERER_WEBGL', k(0x9246));
        break;
      case 'ext_texture_filter_anisotropic':
        Object.defineProperty(e, 'TEXTURE_MAX_ANISOTROPY_EXT', k(0x84FE));
        Object.defineProperty(e, 'MAX_TEXTURE_MAX_ANISOTROPY_EXT', k(0x84FF));
        break;
      case 'oes_texture_half_float':
        Object.defineProperty(e, 'HALF_FLOAT_OES', k(0x8D61));
        break;
      case 'oes_standard_derivatives':
        Object.defineProperty(e, 'FRAGMENT_SHADER_DERIVATIVE_HINT_OES', k(0x8B8B));
        break;
      case 'webgl_depth_texture':
        Object.defineProperty(e, 'UNSIGNED_INT_24_8_WEBGL', k(0x84FA));
        break;
      case 'ext_blend_minmax':
        Object.defineProperty(e, 'MIN_EXT', k(0x8007));
        Object.defineProperty(e, 'MAX_EXT', k(0x8008));
        break;
      case 'ext_srgb':
        Object.defineProperty(e, 'SRGB_EXT', k(0x8C40));
        Object.defineProperty(e, 'SRGB_ALPHA_EXT', k(0x8C42));
        Object.defineProperty(e, 'SRGB8_ALPHA8_EXT', k(0x8C43));
        Object.defineProperty(e, 'FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING_EXT', k(0x8210));
        break;
      case 'webgl_color_buffer_float':
        Object.defineProperty(e, 'RGBA32F_EXT', k(0x8814));
        Object.defineProperty(e, 'FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT', k(0x8211));
        Object.defineProperty(e, 'UNSIGNED_NORMALIZED_EXT', k(0x8C17));
        break;
      case 'ext_color_buffer_half_float':
        Object.defineProperty(e, 'RGBA16F_EXT', k(0x881A));
        Object.defineProperty(e, 'RGB16F_EXT', k(0x881B));
        Object.defineProperty(e, 'FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT', k(0x8211));
        Object.defineProperty(e, 'UNSIGNED_NORMALIZED_EXT', k(0x8C17));
        break;
      case 'khr_parallel_shader_compile':
        Object.defineProperty(e, 'COMPLETION_STATUS_KHR', k(0x91B1));
        e.maxShaderCompilerThreadsKHR = () => {};
        break;
      default:
        break;
    }
    return e;
  }

  const attrArgs = (a) => [a.alpha, a.depth, a.stencil, a.antialias, a.premultipliedAlpha, a.preserveDrawingBuffer];
  function canvasSize(canvas) {
    if (!canvas) return [300, 150];
    const w = canvas.width, h = canvas.height;
    return [w >>> 0, h >>> 0];
  }
  function attrsOf(options) {
    const o = (options && typeof options === 'object') ? options : {};
    const flag = (name, dflt) => (o[name] === undefined ? dflt : !!o[name]);
    return {
      alpha: flag('alpha', true),
      depth: flag('depth', true),
      stencil: flag('stencil', false),
      antialias: flag('antialias', true),
      premultipliedAlpha: flag('premultipliedAlpha', true),
      preserveDrawingBuffer: flag('preserveDrawingBuffer', false),
      powerPreference: ['default', 'low-power', 'high-performance'].includes(o.powerPreference) ? o.powerPreference : 'default',
      failIfMajorPerformanceCaveat: flag('failIfMajorPerformanceCaveat', false),
      desynchronized: flag('desynchronized', false),
      xrCompatible: flag('xrCompatible', false),
    };
  }

  // Contexts of this realm, oldest first (weakly): creating a context past
  // the limit loses the oldest live one of the thread (natives), which
  // learns it here: "lose the context" (isContextLost() is true at once,
  // `webglcontextlost` fires from a task).
  let LIVE = [];
  function noteEvictions() {
    LIVE = LIVE.filter((ref) => {
      const st = ref.deref();
      if (!st) return false;
      if (st.lost) return !st.lostFired;
      if (N.isLost(st.h)) {
        st.lost = true;
        setTimeout(() => fireLost(st), 0);
      }
      return true;
    });
  }

  // Called by the canvas prelude from getContext(). `canvas` is the
  // HTMLCanvasElement or OffscreenCanvas; an OffscreenCanvas has no
  // display surface unless `paint` (the placeholder <canvas> of this
  // thread it was transferred from) or `link` (a placeholder of another
  // thread) present its frames.
  const bridge = {
    create(canvas, webgl2, options, paint, link) {
      const attrs = attrsOf(options);
      const isOffscreen = !!(G.OffscreenCanvas && canvas instanceof G.OffscreenCanvas);
      const offscreen = isOffscreen && !paint && !link;
      const h = N.create(paint || canvas, webgl2, ...attrArgs(attrs), ...canvasSize(canvas), offscreen, link || 0);
      if (typeof h === 'string' || !h) {
        try {
          if (canvas && canvas.dispatchEvent) canvas.dispatchEvent(new WebGLContextEvent('webglcontextcreationerror', { statusMessage: typeof h === 'string' ? h : '' }));
        } catch (e) { /* ignore */ }
        return null;
      }
      const C = webgl2 ? WebGL2RenderingContext : WebGLRenderingContext;
      const ctx = Object.create(C.prototype);
      const st = {
        h, canvas, paint: paint || null, offscreen, link: link || 0, webgl2, attrs, iface: C.name, objects: new Map(), exts: new Map(),
        lost: false, lostFired: false, lostReported: false, restorable: false, lostByExt: false, pendingError: 0,
      };
      STATE.set(ctx, st);
      noteEvictions();
      if (typeof G.WeakRef === 'function') LIVE.push(new G.WeakRef(st));
      return ctx;
    },
    // transferToImageBitmap(): the drawing buffer was taken; a new one
    // (cleared unless preserveDrawingBuffer) replaces it.
    commit(ctx) {
      const st = STATE.get(ctx);
      if (st && !st.lost) N.commit(st.h);
    },
    resize(ctx, w, h) {
      const st = STATE.get(ctx);
      if (st && !st.lost) N.resize(st.h, w, h);
    },
    // [width, height, ArrayBuffer of straight RGBA8, top row first] or null.
    snapshot(ctx) {
      const st = STATE.get(ctx);
      if (!st || st.lost) return null;
      return N.snapshot(st.h);
    },
    handle(ctx) {
      const st = STATE.get(ctx);
      return st && !st.lost ? st.h : null;
    },
  };
  Object.defineProperty(G, '__rustomiumWebGL', { value: bridge, configurable: true, enumerable: false, writable: false });
})
