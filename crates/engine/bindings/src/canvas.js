// Canvas 2D (see canvas.rs): CanvasRenderingContext2D, OffscreenCanvas and
// its 2D context, Path2D, CanvasGradient, CanvasPattern, TextMetrics,
// ImageData, ImageBitmap / createImageBitmap(), and the canvas members of
// HTMLCanvasElement. WebIDL conversions and exceptions are done here; the
// drawing state that rendering needs and the bitmap live natively (`N`).
// Loaded lazily on first use, in window and worker realms.
// https://html.spec.whatwg.org/multipage/canvas.html
(function (N) {
  'use strict';
  const G = globalThis;
  const { def } = N.shared;
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const KEY = Symbol('canvas');
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const domError = (name, msg) => new DOMException(msg, name);
  const need = (args, n, method, iface) => {
    if (args.length < n) {
      throw new TypeError(`Failed to execute '${method}' on '${iface}': ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
    }
  };
  const finite = (...v) => v.every(Number.isFinite);
  // [EnforceRange] long / unsigned long.
  const enforce = (v, what, unsigned) => {
    const n = +v;
    if (!Number.isFinite(n)) throw new TypeError(`${what} is not a finite number.`);
    const t = Math.trunc(n);
    if (unsigned ? (t < 0 || t > 4294967295) : (t < -2147483648 || t > 2147483647)) {
      throw new TypeError(`${what} is outside the accepted range.`);
    }
    return t;
  };
  const toLong = (v) => { const n = +v; return Number.isFinite(n) ? Math.trunc(n) | 0 : 0; };
  // Makes every own member of a prototype enumerable (WebIDL operations
  // and attributes are), and names the interface.
  // How many arguments operations need where their functions have more
  // parameters (their `length`).
  const LENGTHS = {
    arc: 5, arcTo: 5, bezierCurveTo: 6, clip: 0, closePath: 0, createImageData: 1, drawFocusIfNeeded: 1, drawImage: 3,
    ellipse: 7, fill: 0, fillText: 3, getImageData: 4, isPointInPath: 2, isPointInStroke: 2, lineTo: 2, moveTo: 2,
    putImageData: 3, quadraticCurveTo: 4, rect: 4, setTransform: 0, stroke: 0, strokeText: 3,
  };
  const finish = (C, name) => {
    const P = C.prototype;
    const rename = (f, value) => { if (f && f.name !== value) Object.defineProperty(f, 'name', { value, configurable: true }); };
    for (const k of Object.getOwnPropertyNames(P)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(P, k);
      d.enumerable = true;
      Object.defineProperty(P, k, d);
      rename(d.get, `get ${k}`);
      rename(d.set, `set ${k}`);
      if (Object.hasOwn(LENGTHS, k)) Object.defineProperty(d.value, 'length', { value: LENGTHS[k], configurable: true });
    }
    Object.defineProperty(P, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(C, 'name', { value: name });
  };

  // ------------------------------------------------------------ internal state
  const CTX = new WeakMap();      // context -> state record
  const PATHS = new WeakMap();    // Path2D -> handle
  const GRADS = new WeakMap();    // CanvasGradient -> { h, ver }
  const PATTERNS = new WeakMap(); // CanvasPattern -> { h, ver }
  const BITMAPS = new WeakMap();  // ImageBitmap -> { h, w, h2, closed }
  const OFFSCREEN = new WeakMap(); // OffscreenCanvas -> record
  const ELEMENTS = new WeakMap(); // HTMLCanvasElement -> record
  // ImageData -> { w, h, data, colorSpace } (set by the class, which keeps
  // them in private fields: `data` is read in pixel loops).
  let imageDataRecord;

  const rec = (o, iface) => {
    const r = CTX.get(o);
    if (!r) throw new TypeError(`Illegal invocation: not a ${iface}`);
    return r;
  };

  const DEFAULTS = {
    fillStyle: '#000000', strokeStyle: '#000000', globalAlpha: 1, globalCompositeOperation: 'source-over',
    lineWidth: 1, lineCap: 'butt', lineJoin: 'miter', miterLimit: 10, dash: [], lineDashOffset: 0,
    shadowOffsetX: 0, shadowOffsetY: 0, shadowBlur: 0, shadowColor: 'rgba(0, 0, 0, 0)',
    imageSmoothingEnabled: true, imageSmoothingQuality: 'low', filter: 'none',
    font: '10px sans-serif', textAlign: 'start', textBaseline: 'alphabetic', direction: 'inherit',
    letterSpacing: '0px', wordSpacing: '0px', fontKerning: 'auto', fontStretch: 'normal',
    fontVariantCaps: 'normal', textRendering: 'auto', lang: 'inherit',
    fillVer: 0, strokeVer: 0,
  };

  // The bitmap record of an HTMLCanvasElement or OffscreenCanvas:
  // { h: native handle, w, hgt, ctx, kind }.
  function elementRecord(el) {
    let r = ELEMENTS.get(el);
    if (!r) {
      r = { h: null, w: 0, hgt: 0, ctx: null, mode: null, offscreen: null };
      ELEMENTS.set(el, r);
    }
    return r;
  }
  const attrDim = (el, name, dflt) => {
    const v = el.getAttribute(name);
    if (v === null) return dflt;
    const m = /^[\t\n\f\r ]*\+?([0-9]+)/.exec(v);
    if (!m) return dflt;
    const n = parseInt(m[1], 10);
    return n <= 0x7fffffff ? n : dflt;
  };
  const elementSize = (el) => [attrDim(el, 'width', 300), attrDim(el, 'height', 150)];
  // The native bitmap of a canvas element, created on demand and kept in
  // sync with its width/height attributes.
  function elementBitmap(el) {
    const r = elementRecord(el);
    const [w, h] = elementSize(el);
    if (!r.h) {
      r.h = N.newBitmap(w, h);
      r.w = w; r.hgt = h;
      N.bind(r.h, el);
    } else if (r.w !== w || r.hgt !== h) {
      resizeRecord(r, w, h);
    }
    return r;
  }
  function resizeRecord(r, w, h) {
    r.w = w; r.hgt = h;
    if (isWebGL(r)) { G.__rustomiumWebGL.resize(r.ctx, w, h); return; }
    if (r.h) N.resize(r.h, w, h);
    if (r.ctx) resetJsState(CTX.get(r.ctx));
  }
  const isWebGL = (r) => r && (r.mode === 'webgl' || r.mode === 'webgl2');
  // A bitmap handle with a WebGL canvas's current picture.
  function webglBitmap(r) {
    const snap = G.__rustomiumWebGL && G.__rustomiumWebGL.snapshot(r.ctx);
    if (!snap) return null;
    return N.bitmapFromData(snap[2], 0, snap[0], snap[1]);
  }
  function resetJsState(c) {
    c.s = Object.assign({}, DEFAULTS, { dash: [] });
    c.stack = [];
  }

  // currentColor for colours set on a context of a canvas element.
  function currentColorOf(c) {
    const el = c.canvas;
    if (!c.element || !el.isConnected || typeof G.getComputedStyle !== 'function') return null;
    try {
      const col = G.getComputedStyle(el).color;
      const m = /rgba?\(([^)]*)\)/.exec(col || '');
      if (!m) return null;
      const p = m[1].split(/[ ,/]+/).filter(Boolean).map(Number);
      return [p[0], p[1], p[2], p.length > 3 ? Math.round(p[3] * 255) : 255];
    } catch (e) { return null; }
  }
  // (Regular expressions used per call are made once: a literal makes a
  // new object each time it is evaluated.)
  const CURRENT_RE = /currentcolor/i;
  const mentionsCurrent = (s) => CURRENT_RE.test(s);

  // Re-sends a gradient or pattern style whose object changed since it
  // was set (gradients are live objects).
  function sync(c, used) {
    const s = c.s;
    // Drawing with a pattern made from cross-origin content taints.
    const style = used && s[used];
    if (style && typeof style === 'object') {
      const p = PATTERNS.get(style);
      if (p && !p.clean) c.tainted = true;
    }
    const f = s.fillStyle;
    if (typeof f === 'object') {
      const g = GRADS.get(f) || PATTERNS.get(f);
      if (g && g.ver !== s.fillVer) { N.set(c.h, 'fillPaint', g.h); s.fillVer = g.ver; }
    }
    const k = s.strokeStyle;
    if (typeof k === 'object') {
      const g = GRADS.get(k) || PATTERNS.get(k);
      if (g && g.ver !== s.strokeVer) { N.set(c.h, 'strokePaint', g.h); s.strokeVer = g.ver; }
    }
  }

  const fillRuleOf = (v, method, iface) => {
    if (v === undefined) return false;
    const s = String(v);
    if (s === 'nonzero') return false;
    if (s === 'evenodd') return true;
    throw new TypeError(`Failed to execute '${method}' on '${iface}': The provided value '${s}' is not a valid enum value of type CanvasFillRule.`);
  };

  // Whether the bitmap of a canvas record (element or OffscreenCanvas) is
  // origin-clean: a context that drew cross-origin content taints it.
  const recordClean = (r) => !(r && ((r.ctx && CTX.has(r.ctx) && CTX.get(r.ctx).tainted) || r.bitmapClean === false));
  const securityError = () => domError('SecurityError', 'The canvas has been tainted by cross-origin data.');

  // An image source: [nativeSource, width, height, originClean] or null
  // when nothing is drawn; throws for unusable sources.
  function imageSource(image, method, iface) {
    if (G.HTMLCanvasElement && image instanceof G.HTMLCanvasElement) {
      const r = elementRecord(image);
      if (r.offscreen) throw domError('InvalidStateError', 'The canvas has been transferred to an OffscreenCanvas.');
      const [w, h] = elementSize(image);
      if (w === 0 || h === 0) throw domError('InvalidStateError', 'The source canvas has no pixels.');
      if (isWebGL(r)) {
        const bh = webglBitmap(r);
        return bh ? [bh, w, h, true] : null;
      }
      return [elementBitmap(image).h, w, h, recordClean(r)];
    }
    if (G.OffscreenCanvas && image instanceof OffscreenCanvas) {
      const r = OFFSCREEN.get(image);
      if (r.detached) throw domError('InvalidStateError', 'The OffscreenCanvas is detached.');
      if (r.w === 0 || r.hgt === 0) throw domError('InvalidStateError', 'The source canvas has no pixels.');
      if (isWebGL(r)) {
        const bh = webglBitmap(r);
        return bh ? [bh, r.w, r.hgt, true] : null;
      }
      return [offscreenBitmap(image).h, r.w, r.hgt, recordClean(r)];
    }
    if (image instanceof ImageBitmap) {
      const b = BITMAPS.get(image);
      if (!b || b.closed) throw domError('InvalidStateError', 'The ImageBitmap is closed.');
      return [b.h, b.w, b.hgt, b.clean !== false];
    }
    const isImg = (G.HTMLImageElement && image instanceof G.HTMLImageElement) ||
      (G.SVGImageElement && image instanceof G.SVGImageElement);
    if (isImg) {
      const info = N.sourceInfo(image);
      if (info[0] === 2) throw domError('InvalidStateError', 'The image is in a broken state.');
      if (info[0] === 0) return null;
      return [image, info[1], info[2], info[3] !== false];
    }
    // A video draws its current frame at videoWidth x videoHeight, from
    // HAVE_CURRENT_DATA on (before that: nothing).
    if (G.HTMLVideoElement && image instanceof G.HTMLVideoElement) {
      const info = N.sourceInfo(image);
      if (info[0] !== 1) return null;
      return [image, info[1], info[2], info[3] !== false];
    }
    // A VideoFrame draws its visible rect at its display size.
    if (G.VideoFrame && image instanceof G.VideoFrame) {
      const px = G.VideoFrame[Symbol.for('rustomium.videoFramePixels')](image);
      if (!px) return null;
      return [N.bitmapFromData(px[0], 0, px[1], px[2]), px[1], px[2], true];
    }
    throw new TypeError(`Failed to execute '${method}' on '${iface}': The provided value is not of type '(CSSImageValue or HTMLCanvasElement or HTMLImageElement or HTMLVideoElement or ImageBitmap or OffscreenCanvas or SVGImageElement or VideoFrame)'.`);
  }

  // ------------------------------------------------------------ CanvasGradient, CanvasPattern
  class CanvasGradient {
    constructor(key, h) {
      if (key !== KEY) illegal();
      GRADS.set(this, { h, ver: 1 });
    }
    addColorStop(offset, color) {
      const g = GRADS.get(this);
      if (!g) throw new TypeError('Illegal invocation');
      need(arguments, 2, 'addColorStop', 'CanvasGradient');
      const o = +offset;
      if (!Number.isFinite(o)) throw new TypeError("Failed to execute 'addColorStop' on 'CanvasGradient': The provided double value is non-finite.");
      if (o < 0 || o > 1) throw domError('IndexSizeError', `The provided value (${o}) is outside the range [0, 1].`);
      const text = String(color);
      if (!N.addStop(g.h, o, text, null)) throw domError('SyntaxError', `The value provided ('${text}') could not be parsed as a color.`);
      g.ver++;
    }
  }
  finish(CanvasGradient, 'CanvasGradient');

  class CanvasPattern {
    constructor(key, h, clean) {
      if (key !== KEY) illegal();
      PATTERNS.set(this, { h, ver: 1, clean: clean !== false });
    }
    setTransform(transform = {}) {
      const p = PATTERNS.get(this);
      if (!p) throw new TypeError('Illegal invocation');
      const m = matrixInit(transform, 'setTransform', 'CanvasPattern');
      if (!finite(...m)) return;
      N.patternTransform(p.h, ...m);
      p.ver++;
    }
  }
  finish(CanvasPattern, 'CanvasPattern');

  // DOMMatrix2DInit -> [a, b, c, d, e, f] (validation per Geometry 1).
  function matrixInit(o, method, iface) {
    if (o === null || o === undefined) o = {};
    if (typeof o !== 'object' && typeof o !== 'function') {
      throw new TypeError(`Failed to execute '${method}' on '${iface}': The provided value is not of type 'DOMMatrix2DInit'.`);
    }
    const pick = (short, long, dflt) => {
      const a = o[short], b = o[long];
      if (a !== undefined && b !== undefined && !Object.is(+a, +b) && !(Number.isNaN(+a) && Number.isNaN(+b))) {
        throw new TypeError(`Failed to execute '${method}' on '${iface}': The '${short}' and '${long}' members disagree.`);
      }
      return a !== undefined ? +a : b !== undefined ? +b : dflt;
    };
    const m = [pick('a', 'm11', 1), pick('b', 'm12', 0), pick('c', 'm21', 0), pick('d', 'm22', 1), pick('e', 'm41', 0), pick('f', 'm42', 0)];
    for (const k of ['m13', 'm14', 'm23', 'm24', 'm31', 'm32', 'm34', 'm43']) {
      if (o[k] !== undefined && +o[k] !== 0 && o.is2D === true) throw new TypeError(`Failed to execute '${method}' on '${iface}': The matrix is not 2D.`);
    }
    if (o.is2D === true && ((o.m33 !== undefined && +o.m33 !== 1) || (o.m44 !== undefined && +o.m44 !== 1))) {
      throw new TypeError(`Failed to execute '${method}' on '${iface}': The matrix is not 2D.`);
    }
    return m;
  }

  // ------------------------------------------------------------ CanvasFilter
  // https://github.com/whatwg/html/issues/5621 (tentative): filter
  // primitives given as dictionaries, normalized here into the list
  // `N.set(h, 'filterObject', list)` takes (see canvas.rs).
  const FILTERS = new WeakMap(); // CanvasFilter -> normalized list
  const filterError = (msg) => new TypeError(`Failed to construct 'CanvasFilter': ${msg}`);
  // A member present with any value must convert to a finite number.
  const fnum = (o, k, dflt) => {
    if (!(k in o)) return dflt;
    const n = Number(o[k]);
    if (!Number.isFinite(n)) throw filterError(`The '${k}' member is not a finite number.`);
    return n;
  };
  // A number or a list of one or two numbers -> [x, y].
  const fpair = (o, k, dflt, nonNegative) => {
    if (!(k in o)) {
      if (dflt === undefined) throw filterError(`The '${k}' member is required.`);
      return dflt;
    }
    const v = o[k];
    let pair;
    if (Array.isArray(v)) {
      if (v.length < 1 || v.length > 2) throw filterError(`The '${k}' member must have one or two values.`);
      pair = v.map(Number);
      if (pair.length === 1) pair.push(pair[0]);
    } else {
      const n = Number(v);
      pair = [n, n];
    }
    if (!pair.every(Number.isFinite)) throw filterError(`The '${k}' member is not a finite number.`);
    if (nonNegative && pair.some((n) => n < 0)) throw filterError(`The '${k}' member is negative.`);
    return pair;
  };
  const fenum = (o, k, values, dflt) => {
    if (!(k in o)) return dflt;
    const s = typeof o[k] === 'string' ? o[k] : null;
    if (s === null || !values.includes(s)) throw filterError(`The '${k}' member is not one of ${values.join(', ')}.`);
    return s;
  };
  const fcolor = (o, k, dflt) => {
    if (!(k in o)) return dflt;
    const v = o[k];
    if (typeof v !== 'string') throw filterError(`The '${k}' member is not a color.`);
    const s = N.parseColor(v);
    if (s === null) throw filterError(`The '${k}' member is not a color.`);
    return colorComponents(s);
  };
  // A serialized canvas colour -> [r, g, b, a] (0-1).
  function colorComponents(s) {
    if (s[0] === '#') return [parseInt(s.slice(1, 3), 16) / 255, parseInt(s.slice(3, 5), 16) / 255, parseInt(s.slice(5, 7), 16) / 255, 1];
    const m = /\(([^)]*)\)/.exec(s);
    const p = m ? m[1].split(/[ ,/]+/).filter(Boolean).map(Number) : [0, 0, 0, 1];
    return [p[0] / 255, p[1] / 255, p[2] / 255, p.length > 3 ? p[3] : 1];
  }
  const transferFn = (f) => {
    if (f === undefined || f === null) return ['identity'];
    if (typeof f !== 'object') throw filterError('A transfer function must be an object.');
    const type = fenum(f, 'type', ['identity', 'table', 'discrete', 'linear', 'gamma'], 'identity');
    const list = (k) => {
      if (!(k in f)) return [];
      const v = f[k];
      if (!Array.isArray(v)) throw filterError(`The '${k}' member must be a list.`);
      const out = v.map(Number);
      if (!out.every(Number.isFinite)) throw filterError(`The '${k}' member is not a list of finite numbers.`);
      return out;
    };
    switch (type) {
      case 'table': case 'discrete': return [type, ...list('tableValues')];
      case 'linear': return ['linear', fnum(f, 'slope', 1), fnum(f, 'intercept', 0)];
      case 'gamma': return ['gamma', fnum(f, 'amplitude', 1), fnum(f, 'exponent', 1), fnum(f, 'offset', 0)];
      default: return ['identity'];
    }
  };
  function normalizeFilter(o) {
    if (o === null || typeof o !== 'object') throw filterError('A filter primitive must be an object.');
    const name = String(o.name);
    switch (name) {
      case 'gaussianBlur': return ['blur', ...fpair(o, 'stdDeviation', undefined, false).map((v) => Math.max(0, v))];
      case 'dropShadow': {
        const dx = fnum(o, 'dx', 2), dy = fnum(o, 'dy', 2);
        const sd = fpair(o, 'stdDeviation', [2, 2], false).map((v) => Math.max(0, v));
        const color = fcolor(o, 'floodColor', [0, 0, 0, 1]);
        const opacity = Math.min(1, Math.max(0, fnum(o, 'floodOpacity', 1)));
        return ['shadow', dx, dy, sd[0], sd[1], color[0], color[1], color[2], color[3] * opacity];
      }
      case 'colorMatrix': {
        const type = fenum(o, 'type', ['matrix', 'saturate', 'hueRotate', 'luminanceToAlpha'], 'matrix');
        if (type === 'luminanceToAlpha') return ['l2a'];
        if (type === 'matrix') {
          const v = o.values;
          if (!Array.isArray(v) || v.length !== 20) throw filterError("The 'values' member must be a list of 20 numbers.");
          const m = v.map(Number);
          if (!m.every(Number.isFinite)) throw filterError("The 'values' member is not a list of finite numbers.");
          return ['matrix', ...m];
        }
        const a = fnum(o, 'values', type === 'saturate' ? 1 : 0);
        const rad = a * Math.PI / 180, c = Math.cos(rad), s = Math.sin(rad);
        const m = type === 'saturate'
          ? [0.213 + 0.787 * a, 0.715 - 0.715 * a, 0.072 - 0.072 * a, 0, 0, 0.213 - 0.213 * a, 0.715 + 0.285 * a, 0.072 - 0.072 * a, 0, 0,
            0.213 - 0.213 * a, 0.715 - 0.715 * a, 0.072 + 0.928 * a, 0, 0, 0, 0, 0, 1, 0]
          : [0.213 + c * 0.787 - s * 0.213, 0.715 - c * 0.715 - s * 0.715, 0.072 - c * 0.072 + s * 0.928, 0, 0,
            0.213 - c * 0.213 + s * 0.143, 0.715 + c * 0.285 + s * 0.140, 0.072 - c * 0.072 - s * 0.283, 0, 0,
            0.213 - c * 0.213 - s * 0.787, 0.715 - c * 0.715 + s * 0.715, 0.072 + c * 0.928 + s * 0.072, 0, 0, 0, 0, 0, 1, 0];
        return ['matrix', ...m];
      }
      case 'componentTransfer':
        return ['transfer', transferFn(o.funcR), transferFn(o.funcG), transferFn(o.funcB), transferFn(o.funcA)];
      case 'convolveMatrix': {
        const k = o.kernelMatrix;
        if (!Array.isArray(k) || k.length === 0) throw filterError("The 'kernelMatrix' member must be a list of rows.");
        const rows = k.map((row) => {
          if (!Array.isArray(row)) throw filterError("The 'kernelMatrix' rows must be lists.");
          const r2 = row.map(Number);
          if (!r2.every(Number.isFinite)) throw filterError("The 'kernelMatrix' values must be finite numbers.");
          return r2;
        });
        const w = rows[0].length;
        if (rows.some((row) => row.length !== w) || (w === 0 && rows.length > 1)) throw filterError("The 'kernelMatrix' rows must have the same, non-zero length.");
        const flat = rows.flat();
        const sum = flat.reduce((a, b) => a + b, 0);
        const divisor = fnum(o, 'divisor', sum === 0 ? 1 : sum) || 1;
        const preserve = 'preserveAlpha' in o ? !!o.preserveAlpha : false;
        return ['convolve', w, rows.length, divisor, fnum(o, 'bias', 0), preserve ? 1 : 0, ...flat];
      }
      case 'turbulence': {
        fpair(o, 'baseFrequency', [0, 0], true);
        const oct = fnum(o, 'numOctaves', 1);
        if (oct < 0) throw filterError("The 'numOctaves' member is negative.");
        fnum(o, 'seed', 0);
        fenum(o, 'stitchTiles', ['stitch', 'noStitch'], 'noStitch');
        fenum(o, 'type', ['fractalNoise', 'turbulence'], 'turbulence');
        // Not rendered (no noise generator yet).
        return ['none'];
      }
      default:
        return ['none'];
    }
  }
  class CanvasFilter {
    constructor(init) {
      const list = init === undefined || init === null ? [] : Array.isArray(init) ? init : [init];
      FILTERS.set(this, list.map(normalizeFilter));
    }
  }
  finish(CanvasFilter, 'CanvasFilter');

  // ------------------------------------------------------------ TextMetrics
  const METRIC_NAMES = ['width', 'actualBoundingBoxLeft', 'actualBoundingBoxRight', 'fontBoundingBoxAscent',
    'fontBoundingBoxDescent', 'actualBoundingBoxAscent', 'actualBoundingBoxDescent', 'emHeightAscent',
    'emHeightDescent', 'hangingBaseline', 'alphabeticBaseline', 'ideographicBaseline'];
  const METRICS = new WeakMap();
  class TextMetrics {
    constructor(key = null, values) {
      if (key !== KEY) illegal();
      METRICS.set(this, values);
    }
  }
  METRIC_NAMES.forEach((name, i) => {
    def(TextMetrics.prototype, name, {
      get() {
        const v = METRICS.get(this);
        if (!v) throw new TypeError('Illegal invocation');
        return v[i];
      },
    });
  });
  finish(TextMetrics, 'TextMetrics');

  // ------------------------------------------------------------ ImageData
  class ImageData {
    #w; #h; #data; #colorSpace;
    constructor(a, b, c, d) {
      // (From makeImageData: a record already checked.)
      if (a === KEY) {
        this.#w = b.w; this.#h = b.h; this.#data = b.data; this.#colorSpace = b.colorSpace;
        return;
      }
      need(arguments, 2, 'constructor', 'ImageData');
      let w, h, data, settings;
      if (a instanceof Uint8ClampedArray) {
        data = a;
        if (data.length === 0) throw domError('InvalidStateError', 'The input data has zero elements.');
        if (data.length % 4 !== 0) throw domError('InvalidStateError', 'The input data length is not a multiple of 4.');
        w = enforce(b, 'The source width', true);
        if (w === 0) throw domError('IndexSizeError', 'The source width is zero or not a number.');
        const len = data.length / 4;
        if (len % w !== 0) throw domError('IndexSizeError', 'The input data length is not a multiple of (4 * width).');
        h = len / w;
        if (c !== undefined) {
          const hh = enforce(c, 'The source height', true);
          if (hh !== h) throw domError('IndexSizeError', 'The input data length is not equal to (4 * width * height).');
        }
        settings = d;
      } else if (ArrayBuffer.isView(a)) {
        throw new TypeError("Failed to construct 'ImageData': parameter 1 is not of type 'Uint8ClampedArray'.");
      } else {
        w = Number(a) >>> 0;
        h = Number(b) >>> 0;
        if (w === 0) throw domError('IndexSizeError', 'The source width is zero or not a number.');
        if (h === 0) throw domError('IndexSizeError', 'The source height is zero or not a number.');
        if (w * h * 4 > 2147483647) throw new RangeError('Out of memory at ImageData creation.');
        data = new Uint8ClampedArray(w * h * 4);
        settings = c;
      }
      let colorSpace = 'srgb';
      if (settings !== undefined && settings !== null) {
        if (typeof settings !== 'object') throw new TypeError("Failed to construct 'ImageData': The provided value is not of type 'ImageDataSettings'.");
        if (settings.colorSpace !== undefined) {
          const cs = String(settings.colorSpace);
          if (cs !== 'srgb' && cs !== 'display-p3') throw new TypeError(`The provided value '${cs}' is not a valid enum value of type PredefinedColorSpace.`);
          colorSpace = cs;
        }
      }
      this.#w = w; this.#h = h; this.#data = data; this.#colorSpace = colorSpace;
    }
    // (A receiver without the fields throws a TypeError.)
    get width() { return this.#w; }
    get height() { return this.#h; }
    get data() { return this.#data; }
    get colorSpace() { return this.#colorSpace; }
    get pixelFormat() { this.#w; return 'rgba-unorm8'; }
    static {
      imageDataRecord = (o) => (#w in o)
        ? { w: o.#w, h: o.#h, data: o.#data, colorSpace: o.#colorSpace }
        : undefined;
    }
  }
  finish(ImageData, 'ImageData');
  const makeImageData = (w, h, buffer, colorSpace) => {
    const data = buffer ? new Uint8ClampedArray(buffer) : new Uint8ClampedArray(w * h * 4);
    return new ImageData(KEY, { w, h, data, colorSpace: colorSpace || 'srgb' });
  };

  // ------------------------------------------------------------ ImageBitmap
  class ImageBitmap {
    constructor(key, h, w, hgt, clean) {
      if (key !== KEY) illegal();
      BITMAPS.set(this, { h, w, hgt, closed: false, clean: clean !== false });
    }
    get width() { const b = BITMAPS.get(this); if (!b) throw new TypeError('Illegal invocation'); return b.closed ? 0 : b.w; }
    get height() { const b = BITMAPS.get(this); if (!b) throw new TypeError('Illegal invocation'); return b.closed ? 0 : b.hgt; }
    close() {
      const b = BITMAPS.get(this);
      if (!b) throw new TypeError('Illegal invocation');
      b.closed = true;
      N.closeBitmap(b.h);
    }
  }
  finish(ImageBitmap, 'ImageBitmap');

  // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-createimagebitmap
  function createImageBitmap(image, ...rest) {
    return new Promise((resolve, reject) => {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createImageBitmap': 1 argument required, but only 0 present.");
      let crop = null;
      if (rest.length >= 4) {
        crop = rest.slice(0, 4).map((v, i) => enforce(v, ['sx', 'sy', 'sw', 'sh'][i], false));
        if (crop[2] === 0 || crop[3] === 0) throw new RangeError(`The crop rect ${crop[2] === 0 ? 'width' : 'height'} is 0.`);
      } else if (rest.length > 1 && rest.length < 4) {
        throw new TypeError("Failed to execute 'createImageBitmap': overload resolution failed.");
      }
      let src;
      if (image instanceof ImageData) {
        const r = imageDataRecord(image);
        if (r.data.buffer.detached) throw domError('InvalidStateError', 'The ImageData has been detached.');
        src = [N.bitmapFromData(r.data.buffer, r.data.byteOffset, r.w, r.h), r.w, r.h];
      } else if (G.Blob && image instanceof G.Blob) {
        // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-createimagebitmap
        // (Blob: read the bytes, decode; an undecodable image rejects with
        // InvalidStateError).
        image.arrayBuffer().then((buf) => {
          const d = N.decodeBitmap(buf);
          if (!d) throw domError('InvalidStateError', 'The source image could not be decoded.');
          let [sx, sy, sw, sh] = crop || [0, 0, d[1], d[2]];
          if (sw < 0) { sx += sw; sw = -sw; }
          if (sh < 0) { sy += sh; sh = -sh; }
          if (!crop) return new ImageBitmap(KEY, d[0], d[1], d[2]);
          const h = N.newImageBitmap(d[0], sx, sy, sw, sh);
          if (!h) throw domError('InvalidStateError', 'The ImageBitmap could not be allocated.');
          return new ImageBitmap(KEY, h, sw, sh);
        }).then(resolve, reject);
        return;
      } else {
        src = imageSource(image, 'createImageBitmap', 'Window');
        if (!src) throw domError('InvalidStateError', 'The source image is not yet decoded.');
        if (src[1] === 0 || src[2] === 0) throw domError('InvalidStateError', 'The source image has no pixels.');
      }
      let [sx, sy, sw, sh] = crop || [0, 0, src[1], src[2]];
      if (sw < 0) { sx += sw; sw = -sw; }
      if (sh < 0) { sy += sh; sh = -sh; }
      const h = N.newImageBitmap(src[0], sx, sy, sw, sh);
      if (!h) throw domError('InvalidStateError', 'The ImageBitmap could not be allocated.');
      resolve(new ImageBitmap(KEY, h, sw, sh, src[3] !== false));
    });
  }

  // ------------------------------------------------------------ Path2D
  const PATH_OPS = { moveTo: [0, 2], lineTo: [1, 2], closePath: [2, 0], quadraticCurveTo: [3, 4],
    bezierCurveTo: [4, 6], arcTo: [5, 5], arc: [6, 5], ellipse: [7, 7], rect: [8, 4] };
  // Installs the CanvasPath mixin on a prototype; `target(this)` is the
  // native path target.
  function installPathMethods(P, iface, target) {
    for (const name of Object.keys(PATH_OPS)) {
      const [op, n] = PATH_OPS[name];
      const f = {
        [name](a, b, c, d, e, f, g, h) {
          const t = target(this);
          need(arguments, n, name, iface);
          let ccw = 0;
          if (op === 6) ccw = f ? 1 : 0;
          if (op === 7) ccw = h ? 1 : 0;
          const ok = op === 6 ? N.path(t, op, +a, +b, +c, +d, +e, ccw, 0, 0)
            : op === 7 ? N.path(t, op, +a, +b, +c, +d, +e, +f, +g, ccw)
              : N.path(t, op, +a, +b, +c, +d, +e, +f, 0, 0);
          if (!ok) throw domError('IndexSizeError', `The radius provided is negative.`);
        },
      }[name];
      def(P, name, { value: f, writable: true });
    }
    def(P, 'roundRect', {
      writable: true,
      value: function roundRect(x, y, w, h, radii = 0) {
        const t = target(this);
        need(arguments, 4, 'roundRect', iface);
        x = +x; y = +y; w = +w; h = +h;
        let list;
        if (typeof radii === 'object' && radii !== null && typeof radii[Symbol.iterator] === 'function') list = Array.from(radii);
        else list = [radii];
        if (list.length < 1 || list.length > 4) throw new RangeError(`Failed to execute 'roundRect' on '${iface}': ${list.length} radii provided. Between one and four radii are necessary.`);
        const conv = [];
        let skip = !finite(x, y, w, h);
        for (const r of list) {
          let rx, ry;
          if (typeof r === 'object' && r !== null) {
            rx = r.x === undefined ? 0 : +r.x;
            ry = r.y === undefined ? 0 : +r.y;
          } else {
            rx = ry = +r;
          }
          if (!finite(rx, ry)) { skip = true; continue; }
          if (rx < 0 || ry < 0) throw new RangeError(`Failed to execute 'roundRect' on '${iface}': Radius value ${rx < 0 ? rx : ry} is negative.`);
          conv.push([rx, ry]);
        }
        if (skip) return;
        let ul, ur, lr, ll;
        switch (conv.length) {
          case 4: [ul, ur, lr, ll] = conv; break;
          case 3: [ul, ur, lr] = conv; ll = ur; break;
          case 2: [ul, ur] = conv; lr = ul; ll = ur; break;
          default: ul = ur = lr = ll = conv[0];
        }
        N.roundRect(t, x, y, w, h, [...ul, ...ur, ...lr, ...ll]);
      },
    });
  }

  class Path2D {
    constructor(path) {
      let src;
      if (path instanceof Path2D) src = PATHS.get(path);
      else if (path !== undefined) src = String(path);
      PATHS.set(this, N.newPath(src));
    }
    addPath(path, transform = undefined) {
      const h = PATHS.get(this);
      if (!h) throw new TypeError('Illegal invocation');
      need(arguments, 1, 'addPath', 'Path2D');
      if (!(path instanceof Path2D)) throw new TypeError("Failed to execute 'addPath' on 'Path2D': parameter 1 is not of type 'Path2D'.");
      const m = matrixInit(transform, 'addPath', 'Path2D');
      N.addPath(h, PATHS.get(path), ...m);
    }
  }
  installPathMethods(Path2D.prototype, 'Path2D', (p) => {
    const h = PATHS.get(p);
    if (!h) throw new TypeError('Illegal invocation');
    return h;
  });
  finish(Path2D, 'Path2D');
  const pathHandle = (p, method, iface) => {
    if (!(p instanceof Path2D)) throw new TypeError(`Failed to execute '${method}' on '${iface}': parameter 1 is not of type 'Path2D'.`);
    return PATHS.get(p);
  };

  // ------------------------------------------------------------ the 2D context
  const ENUMS = {
    lineCap: ['butt', 'round', 'square'],
    lineJoin: ['round', 'bevel', 'miter'],
    textAlign: ['start', 'end', 'left', 'right', 'center'],
    textBaseline: ['top', 'hanging', 'middle', 'alphabetic', 'ideographic', 'bottom'],
    direction: ['ltr', 'rtl', 'inherit'],
    imageSmoothingQuality: ['low', 'medium', 'high'],
    fontKerning: ['auto', 'normal', 'none'],
    fontStretch: ['ultra-condensed', 'extra-condensed', 'condensed', 'semi-condensed', 'normal',
      'semi-expanded', 'expanded', 'extra-expanded', 'ultra-expanded'],
    fontVariantCaps: ['normal', 'small-caps', 'all-small-caps', 'petite-caps', 'all-petite-caps', 'unicase', 'titling-caps'],
    textRendering: ['auto', 'optimizeSpeed', 'optimizeLegibility', 'geometricPrecision'],
  };
  const smoothingKey = (s) => (!s.imageSmoothingEnabled ? 'off' : s.imageSmoothingQuality === 'high' ? 'high' : 'low');

  // A CSS <length> for letterSpacing / wordSpacing -> [serialized, px] or null.
  const SPACING_RE = /^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(px|em|rem|pt|pc|in|cm|mm|q|ex|ch|ic)?\s*$/i;
  function parseSpacing(v, fontPx) {
    const m = SPACING_RE.exec(v);
    if (!m) return null;
    const n = +m[1];
    const u = (m[2] || '').toLowerCase();
    if (!u && n !== 0) return null;
    const k = { '': 1, px: 1, em: fontPx, rem: 10, pt: 4 / 3, pc: 16, in: 96, cm: 96 / 2.54, mm: 96 / 25.4, q: 96 / 101.6, ex: fontPx / 2, ch: fontPx / 2, ic: fontPx }[u];
    return [`${n}${u || 'px'}`, n * k];
  }
  const FONT_PX_RE = /([\d.]+)px/;
  const fontPx = (font) => { const m = FONT_PX_RE.exec(font); return m ? +m[1] : 10; };

  function resolvedRtl(c) {
    const d = c.s.direction;
    if (d === 'rtl') return true;
    if (d === 'ltr') return false;
    // `inherit`: the canvas element's direction (its nearest `dir`).
    if (!c.element) return false;
    const host = c.canvas.closest('[dir]');
    return !!host && String(host.getAttribute('dir')).toLowerCase() === 'rtl';
  }

  // Defines the members of CanvasRenderingContext2D /
  // OffscreenCanvasRenderingContext2D on `C`.
  function defineContext(C, iface) {
    const P = C.prototype;
    const r = (o) => rec(o, iface);
    const m = (name, f) => def(P, name, { value: f, writable: true });
    const attr = (name, get, set) => def(P, name, { get, set });

    attr('canvas', function () { return r(this).canvas; });
    m('getContextAttributes', function getContextAttributes() {
      const c = r(this);
      return Object.assign({}, c.attrs);
    });
    m('isContextLost', function isContextLost() { r(this); return false; });

    // state
    m('save', function save() {
      const c = r(this);
      if (c.stack.length >= 65536) return;
      c.stack.push(Object.assign({}, c.s, { dash: c.s.dash.slice() }));
      N.save(c.h);
    });
    m('restore', function restore() {
      const c = r(this);
      if (!c.stack.length) return;
      if (c.stack[c.stack.length - 1].layer) {
        throw domError('InvalidStateError', 'restore() cannot close a layer: call endLayer() first.');
      }
      c.s = c.stack.pop();
      N.restore(c.h);
    });
    // https://github.com/whatwg/html/pull/9537 (canvas layers)
    m('beginLayer', function beginLayer(options) {
      const c = r(this);
      if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
        throw new TypeError(`Failed to execute 'beginLayer' on '${iface}': The provided value is not of type 'BeginLayerOptions'.`);
      }
      let kind = 0, filter = null;
      const f = options === undefined || options === null ? undefined : options.filter;
      if (f !== undefined && f !== null) {
        if (f instanceof CanvasFilter) { kind = 2; filter = FILTERS.get(f); }
        else if (typeof f === 'object' || typeof f === 'function') {
          // A CanvasFilterInput (dictionary or list), validated first.
          const list = Array.isArray(f) ? f : [f];
          kind = 2; filter = list.map(normalizeFilter);
        } else { kind = 1; filter = String(f); }
      }
      const saved = Object.assign({}, c.s, { dash: c.s.dash.slice() });
      saved.layer = true;
      c.stack.push(saved);
      Object.assign(c.s, { globalAlpha: 1, globalCompositeOperation: 'source-over', shadowOffsetX: 0, shadowOffsetY: 0,
        shadowBlur: 0, shadowColor: 'rgba(0, 0, 0, 0)', filter: 'none' });
      N.beginLayer(c.h, kind, filter);
    });
    m('endLayer', function endLayer() {
      const c = r(this);
      const top = c.stack[c.stack.length - 1];
      if (!top || !top.layer) throw domError('InvalidStateError', 'endLayer() must match a beginLayer() (with no unmatched save()).');
      c.stack.pop();
      delete top.layer;
      c.s = top;
      N.endLayer(c.h);
    });
    m('reset', function reset() {
      const c = r(this);
      resetJsState(c);
      N.reset(c.h);
    });

    // transformations
    m('scale', function scale(x, y) { const c = r(this); need(arguments, 2, 'scale', iface); N.xform(c.h, 2, +x, +y, 0, 0, 0, 0); });
    m('rotate', function rotate(a) { const c = r(this); need(arguments, 1, 'rotate', iface); N.xform(c.h, 3, +a, 0, 0, 0, 0, 0); });
    m('translate', function translate(x, y) { const c = r(this); need(arguments, 2, 'translate', iface); N.xform(c.h, 4, +x, +y, 0, 0, 0, 0); });
    m('transform', function transform(a, b, cc, d, e, f) {
      const c = r(this); need(arguments, 6, 'transform', iface);
      N.xform(c.h, 0, +a, +b, +cc, +d, +e, +f);
    });
    m('setTransform', function setTransform(a, b, cc, d, e, f) {
      const c = r(this);
      if (arguments.length <= 1) {
        const mm = matrixInit(a, 'setTransform', iface);
        if (!finite(...mm)) return;
        N.xform(c.h, 1, ...mm);
        return;
      }
      need(arguments, 6, 'setTransform', iface);
      N.xform(c.h, 1, +a, +b, +cc, +d, +e, +f);
    });
    m('getTransform', function getTransform() {
      const c = r(this);
      return new G.DOMMatrix(N.getTransform(c.h));
    });
    m('resetTransform', function resetTransform() { const c = r(this); N.xform(c.h, 1, 1, 0, 0, 1, 0, 0); });

    // compositing
    attr('globalAlpha', function () { return r(this).s.globalAlpha; }, function (v) {
      const c = r(this); const n = +v;
      if (!Number.isFinite(n) || n < 0 || n > 1) return;
      c.s.globalAlpha = n; N.set(c.h, 'alpha', n);
    });
    attr('globalCompositeOperation', function () { return r(this).s.globalCompositeOperation; }, function (v) {
      const c = r(this); const s = String(v);
      if (N.set(c.h, 'op', s) !== null) c.s.globalCompositeOperation = s;
    });
    attr('imageSmoothingEnabled', function () { return r(this).s.imageSmoothingEnabled; }, function (v) {
      const c = r(this); c.s.imageSmoothingEnabled = !!v; N.set(c.h, 'smoothing', smoothingKey(c.s));
    });
    attr('imageSmoothingQuality', function () { return r(this).s.imageSmoothingQuality; }, function (v) {
      const c = r(this); const s = String(v);
      if (!ENUMS.imageSmoothingQuality.includes(s)) return;
      c.s.imageSmoothingQuality = s; N.set(c.h, 'smoothing', smoothingKey(c.s));
    });

    // colours and styles
    for (const [name, colorKey, paintKey, verKey] of [['fillStyle', 'fillColor', 'fillPaint', 'fillVer'], ['strokeStyle', 'strokeColor', 'strokePaint', 'strokeVer']]) {
      // The text of the colour last set (without currentcolor): setting
      // it again changes nothing (the native state is saved and restored
      // with `c.s`).
      const srcKey = name + 'Src';
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this);
        if (typeof v === 'string' && v === c.s[srcKey]) return;
        const g = (v instanceof CanvasGradient && GRADS.get(v)) || (v instanceof CanvasPattern && PATTERNS.get(v));
        if (g) {
          c.s[name] = v;
          c.s[verKey] = g.ver;
          c.s[srcKey] = undefined;
          N.set(c.h, paintKey, g.h);
          return;
        }
        const s = String(v);
        const current = mentionsCurrent(s);
        const out = N.set(c.h, colorKey, s, current ? currentColorOf(c) : null);
        if (out !== null) { c.s[name] = out; c.s[verKey] = 0; c.s[srcKey] = current ? undefined : s; }
      });
    }
    m('createLinearGradient', function createLinearGradient(x0, y0, x1, y1) {
      r(this); need(arguments, 4, 'createLinearGradient', iface);
      const a = [+x0, +y0, +x1, +y1];
      if (!finite(...a)) throw new TypeError("Failed to execute 'createLinearGradient': The provided double value is non-finite.");
      return new CanvasGradient(KEY, N.newGradient(0, ...a, 0, 0));
    });
    m('createRadialGradient', function createRadialGradient(x0, y0, r0, x1, y1, r1) {
      r(this); need(arguments, 6, 'createRadialGradient', iface);
      const a = [+x0, +y0, +r0, +x1, +y1, +r1];
      if (!finite(...a)) throw new TypeError("Failed to execute 'createRadialGradient': The provided double value is non-finite.");
      if (a[2] < 0 || a[5] < 0) throw domError('IndexSizeError', `The ${a[2] < 0 ? 'r0' : 'r1'} provided is less than 0.`);
      return new CanvasGradient(KEY, N.newGradient(1, ...a));
    });
    m('createConicGradient', function createConicGradient(angle, x, y) {
      r(this); need(arguments, 3, 'createConicGradient', iface);
      const a = [+angle, +x, +y];
      if (!finite(...a)) throw new TypeError("Failed to execute 'createConicGradient': The provided double value is non-finite.");
      return new CanvasGradient(KEY, N.newGradient(2, ...a, 0, 0, 0));
    });
    m('createPattern', function createPattern(image, repetition) {
      r(this); need(arguments, 2, 'createPattern', iface);
      const src = imageSource(image, 'createPattern', iface);
      let rep = repetition === null ? '' : String(repetition);
      if (rep === '') rep = 'repeat';
      if (!['repeat', 'repeat-x', 'repeat-y', 'no-repeat'].includes(rep)) {
        throw domError('SyntaxError', `The provided type ('${rep}') is not one of 'repeat', 'no-repeat', 'repeat-x', or 'repeat-y'.`);
      }
      if (!src) return null;
      if (src[1] === 0 || src[2] === 0) throw domError('InvalidStateError', 'The source image has no pixels.');
      const h = N.newPattern(src[0], rep === 'repeat' || rep === 'repeat-x', rep === 'repeat' || rep === 'repeat-y');
      return h ? new CanvasPattern(KEY, h, src[3]) : null;
    });

    // shadows
    for (const [name, key] of [['shadowOffsetX', 'shadowX'], ['shadowOffsetY', 'shadowY'], ['shadowBlur', 'shadowBlur']]) {
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this); const n = +v;
        if (!Number.isFinite(n) || (name === 'shadowBlur' && n < 0)) return;
        c.s[name] = n; N.set(c.h, key, n);
      });
    }
    attr('shadowColor', function () { return r(this).s.shadowColor; }, function (v) {
      const c = r(this); const s = String(v);
      const out = N.set(c.h, 'shadowColor', s, mentionsCurrent(s) ? currentColorOf(c) : null);
      if (out !== null) c.s.shadowColor = out;
    });
    // https://html.spec.whatwg.org/multipage/canvas.html#filters
    attr('filter', function () { return r(this).s.filter; }, function (v) {
      const c = r(this);
      if (v instanceof CanvasFilter) {
        c.s.filter = v;
        N.set(c.h, 'filterObject', FILTERS.get(v));
        return;
      }
      const s = String(v);
      if (s.trim() === '' || /[;{}]/.test(s)) return;
      const out = N.set(c.h, 'filter', s, mentionsCurrent(s) ? currentColorOf(c) : null);
      if (out !== null) c.s.filter = s;
    });

    // rectangles
    for (const [name, op] of [['clearRect', 2], ['fillRect', 0], ['strokeRect', 1]]) {
      m(name, {
        [name](x, y, w, h) {
          const c = r(this); need(arguments, 4, name, iface);
          if (op !== 2) sync(c, op === 0 ? 'fillStyle' : 'strokeStyle');
          N.rect(c.h, op, +x, +y, +w, +h);
        },
      }[name]);
    }

    // paths
    installPathMethods(P, iface, (o) => r(o).h);
    m('beginPath', function beginPath() { N.path(r(this).h, 9, 0, 0, 0, 0, 0, 0, 0, 0); });
    const pathArgs = (args, method) => {
      if (args[0] instanceof Path2D) return [PATHS.get(args[0]), fillRuleOf(args[1], method, iface)];
      if (args.length >= 2) pathHandle(args[0], method, iface);
      return [null, fillRuleOf(args[0], method, iface)];
    };
    m('fill', function fill(a, b) { const c = r(this); const [p, eo] = pathArgs(arguments, 'fill'); sync(c, 'fillStyle'); N.draw(c.h, 0, p, eo); });
    m('stroke', function stroke(path) {
      const c = r(this);
      let p = null;
      if (arguments.length > 0) p = pathHandle(path, 'stroke', iface);
      sync(c, 'strokeStyle');
      N.draw(c.h, 1, p, false);
    });
    m('clip', function clip(a, b) { const c = r(this); const [p, eo] = pathArgs(arguments, 'clip'); N.draw(c.h, 2, p, eo); });
    m('isPointInPath', function isPointInPath(a, b, cc, d) {
      const c = r(this);
      if (a instanceof Path2D) {
        need(arguments, 3, 'isPointInPath', iface);
        return N.hit(c.h, false, PATHS.get(a), +b, +cc, fillRuleOf(d, 'isPointInPath', iface));
      }
      need(arguments, 2, 'isPointInPath', iface);
      if (arguments.length >= 4) pathHandle(a, 'isPointInPath', iface);
      return N.hit(c.h, false, null, +a, +b, fillRuleOf(cc, 'isPointInPath', iface));
    });
    m('isPointInStroke', function isPointInStroke(a, b, cc) {
      const c = r(this);
      if (a instanceof Path2D) {
        need(arguments, 3, 'isPointInStroke', iface);
        return N.hit(c.h, true, PATHS.get(a), +b, +cc, false);
      }
      need(arguments, 2, 'isPointInStroke', iface);
      if (arguments.length >= 3) pathHandle(a, 'isPointInStroke', iface);
      return N.hit(c.h, true, null, +a, +b, false);
    });
    if (iface === 'CanvasRenderingContext2D') {
      m('drawFocusIfNeeded', function drawFocusIfNeeded(a, b) {
        r(this); need(arguments, 1, 'drawFocusIfNeeded', iface);
        const el = arguments.length >= 2 ? b : a;
        if (arguments.length >= 2) pathHandle(a, 'drawFocusIfNeeded', iface);
        if (!(G.Element && el instanceof G.Element)) throw new TypeError("Failed to execute 'drawFocusIfNeeded': parameter is not of type 'Element'.");
      });
    }

    // text
    m('fillText', function fillText(text, x, y, maxWidth) {
      const c = r(this); need(arguments, 3, 'fillText', iface);
      sync(c, 'fillStyle');
      N.set(c.h, 'rtl', resolvedRtl(c));
      N.text(c.h, String(text), +x, +y, arguments.length > 3 && maxWidth !== undefined ? +maxWidth : undefined, false);
    });
    m('strokeText', function strokeText(text, x, y, maxWidth) {
      const c = r(this); need(arguments, 3, 'strokeText', iface);
      sync(c, 'strokeStyle');
      N.set(c.h, 'rtl', resolvedRtl(c));
      N.text(c.h, String(text), +x, +y, arguments.length > 3 && maxWidth !== undefined ? +maxWidth : undefined, true);
    });
    m('measureText', function measureText(text) {
      const c = r(this); need(arguments, 1, 'measureText', iface);
      N.set(c.h, 'rtl', resolvedRtl(c));
      return new TextMetrics(KEY, N.measure(c.h, String(text)));
    });
    const FONT_RELATIVE_RE = /(em|%|larger|smaller|ex|ch)\b|%/i;
    const FONT_ROOT_RE = /r(em|ex|ch)\b/i;
    attr('font', function () { return r(this).s.font; }, function (v) {
      const c = r(this); const s = String(v);
      // (The text last set, when it has no relative size: the same again
      // changes nothing.)
      if (s === c.s.fontSrc) return;
      const relative = FONT_RELATIVE_RE.test(s);
      let base = 10;
      if (relative && c.element && c.canvas.isConnected && typeof G.getComputedStyle === 'function') {
        try { base = parseFloat(G.getComputedStyle(c.canvas).fontSize) || 10; } catch (e) { /* default */ }
      }
      // rem / rex / rch: the root element's font size (HTML: the canvas
      // element's document; 10px for OffscreenCanvas).
      let root = 10;
      if (FONT_ROOT_RE.test(s) && c.element && typeof G.getComputedStyle === 'function') {
        const de = c.canvas.ownerDocument && c.canvas.ownerDocument.documentElement;
        try { root = (de && parseFloat(G.getComputedStyle(de).fontSize)) || 10; } catch (e) { /* default */ }
      }
      const out = N.set(c.h, 'font', s, base, root);
      if (out !== null) {
        c.s.font = out;
        c.s.fontSrc = relative ? undefined : s;
        // Relative spacings follow the font size.
        for (const k of ['letterSpacing', 'wordSpacing']) {
          const p = parseSpacing(c.s[k], fontPx(out));
          if (p) N.set(c.h, k, p[1]);
        }
      }
    });
    for (const name of ['textAlign', 'textBaseline', 'direction', 'fontKerning', 'fontStretch', 'fontVariantCaps', 'textRendering']) {
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this); const s = String(v);
        if (!ENUMS[name].includes(s)) return;
        c.s[name] = s;
        if (name === 'textAlign') N.set(c.h, 'align', s);
        else if (name === 'textBaseline') N.set(c.h, 'baseline', s);
      });
    }
    attr('lang', function () { return r(this).s.lang; }, function (v) { r(this).s.lang = String(v); });
    for (const name of ['letterSpacing', 'wordSpacing']) {
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this);
        const p = parseSpacing(String(v), fontPx(c.s.font));
        if (!p) return;
        c.s[name] = p[0];
        N.set(c.h, name, p[1]);
      });
    }

    // line styles
    attr('lineWidth', function () { return r(this).s.lineWidth; }, function (v) {
      const c = r(this); const n = +v;
      if (!Number.isFinite(n) || n <= 0) return;
      c.s.lineWidth = n; N.set(c.h, 'lineWidth', n);
    });
    attr('miterLimit', function () { return r(this).s.miterLimit; }, function (v) {
      const c = r(this); const n = +v;
      if (!Number.isFinite(n) || n <= 0) return;
      c.s.miterLimit = n; N.set(c.h, 'miterLimit', n);
    });
    attr('lineDashOffset', function () { return r(this).s.lineDashOffset; }, function (v) {
      const c = r(this); const n = +v;
      if (!Number.isFinite(n)) return;
      c.s.lineDashOffset = n; N.set(c.h, 'dashOffset', n);
    });
    for (const name of ['lineCap', 'lineJoin']) {
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this); const s = String(v);
        if (!ENUMS[name].includes(s)) return;
        c.s[name] = s; N.set(c.h, name, s);
      });
    }
    m('setLineDash', function setLineDash(segments) {
      const c = r(this); need(arguments, 1, 'setLineDash', iface);
      if (typeof segments !== 'object' || segments === null || typeof segments[Symbol.iterator] !== 'function') {
        throw new TypeError("Failed to execute 'setLineDash': The provided value cannot be converted to a sequence.");
      }
      const list = Array.from(segments, (x) => +x);
      if (list.some((x) => !Number.isFinite(x) || x < 0)) return;
      c.s.dash = list;
      N.setDash(c.h, list);
    });
    m('getLineDash', function getLineDash() {
      const s = r(this).s;
      return s.dash.length % 2 ? s.dash.concat(s.dash) : s.dash.slice();
    });

    // images
    m('drawImage', function drawImage(image, a, b, cc, d, e, f, g, h) {
      const c = r(this);
      const n = arguments.length;
      if (n < 3) need(arguments, 3, 'drawImage', iface);
      if (n !== 3 && n !== 5 && n !== 9) throw new TypeError(`Failed to execute 'drawImage' on '${iface}': Valid arities are: [3, 5, 9], but ${n} arguments provided.`);
      const args = Array.prototype.slice.call(arguments, 1).map(Number);
      const src = imageSource(image, 'drawImage', iface);
      if (!src) return;
      if (!finite(...args)) return;
      const [, sw0, sh0] = src;
      let sx = 0, sy = 0, sw = sw0, sh = sh0, dx, dy, dw, dh;
      if (n === 3) { [dx, dy] = args; dw = sw0; dh = sh0; }
      else if (n === 5) { [dx, dy, dw, dh] = args; }
      else { [sx, sy, sw, sh, dx, dy, dw, dh] = args; }
      if (sw === 0 || sh === 0) return;
      if (!src[3]) c.tainted = true;
      N.drawImage(c.h, src[0], sx, sy, sw, sh, dx, dy, dw, dh);
    });
    m('createImageData', function createImageData(a, b, settings) {
      r(this); need(arguments, 1, 'createImageData', iface);
      if (arguments.length === 1) {
        if (!(a instanceof ImageData)) throw new TypeError(`Failed to execute 'createImageData' on '${iface}': parameter 1 is not of type 'ImageData'.`);
        const d = imageDataRecord(a);
        return makeImageData(d.w, d.h, null, d.colorSpace);
      }
      const w = Math.abs(enforce(a, 'The source width', false));
      const h = Math.abs(enforce(b, 'The source height', false));
      if (w === 0 || h === 0) throw domError('IndexSizeError', `The source ${w === 0 ? 'width' : 'height'} is 0.`);
      if (w * h * 4 > 2147483647) throw new RangeError('Out of memory at ImageData creation.');
      return makeImageData(w, h, null, settings && settings.colorSpace === 'display-p3' ? 'display-p3' : 'srgb');
    });
    m('getImageData', function getImageData(sx, sy, sw, sh, settings) {
      const c = r(this); need(arguments, 4, 'getImageData', iface);
      let x = enforce(sx, 'sx', false), y = enforce(sy, 'sy', false);
      let w = enforce(sw, 'The source width', false), h = enforce(sh, 'The source height', false);
      if (w === 0 || h === 0) throw domError('IndexSizeError', `The source ${w === 0 ? 'width' : 'height'} is 0.`);
      if (c.tainted) throw securityError();
      if (w < 0) { x += w; w = -w; }
      if (h < 0) { y += h; h = -h; }
      if (w * h * 4 > 2147483647) throw new RangeError('Out of memory at ImageData creation.');
      const buf = N.getImageData(c.h, x, y, w, h);
      return makeImageData(w, h, buf, settings && settings.colorSpace === 'display-p3' ? 'display-p3' : 'srgb');
    });
    m('putImageData', function putImageData(data, dx, dy, dirtyX, dirtyY, dirtyW, dirtyH) {
      const c = r(this);
      const n = arguments.length;
      need(arguments, 3, 'putImageData', iface);
      if (n !== 3 && n !== 7) throw new TypeError(`Failed to execute 'putImageData' on '${iface}': Valid arities are: [3, 7], but ${n} arguments provided.`);
      if (!(data instanceof ImageData)) throw new TypeError(`Failed to execute 'putImageData' on '${iface}': parameter 1 is not of type 'ImageData'.`);
      const d = imageDataRecord(data);
      if (!finite(+dx, +dy) || (n === 7 && !finite(+dirtyX, +dirtyY, +dirtyW, +dirtyH))) {
        throw new TypeError(`Failed to execute 'putImageData' on '${iface}': The provided double value is non-finite.`);
      }
      const x = toLong(dx), y = toLong(dy);
      let rect = [0, 0, d.w, d.h];
      if (n === 7) rect = [toLong(dirtyX), toLong(dirtyY), toLong(dirtyW), toLong(dirtyH)];
      if (d.data.buffer.detached) throw domError('InvalidStateError', 'The source data has been detached.');
      N.putImageData(c.h, d.data.buffer, d.data.byteOffset, d.w, d.h, x, y, ...rect);
    });
  }

  function newContext(C, canvas, handle, element, options) {
    const ctx = Object.create(C.prototype);
    const attrs = { alpha: true, colorSpace: 'srgb', desynchronized: false, willReadFrequently: false };
    if (options !== undefined && options !== null && typeof options === 'object') {
      if (options.alpha !== undefined) attrs.alpha = !!options.alpha;
      if (options.desynchronized !== undefined) attrs.desynchronized = !!options.desynchronized;
      if (options.willReadFrequently !== undefined) attrs.willReadFrequently = !!options.willReadFrequently;
      if (options.colorSpace !== undefined) {
        const cs = String(options.colorSpace);
        if (cs !== 'srgb' && cs !== 'display-p3') throw new TypeError(`The provided value '${cs}' is not a valid enum value of type PredefinedColorSpace.`);
        attrs.colorSpace = cs;
      }
    }
    const c = { h: handle, canvas, element, attrs, s: null, stack: [] };
    resetJsState(c);
    CTX.set(ctx, c);
    return ctx;
  }
  // Extra or non-object options are ignored (as browsers do).
  const contextOptions = () => {};

  class CanvasRenderingContext2D {
    constructor() { illegal(); }
  }
  defineContext(CanvasRenderingContext2D, 'CanvasRenderingContext2D');
  finish(CanvasRenderingContext2D, 'CanvasRenderingContext2D');

  class OffscreenCanvasRenderingContext2D {
    constructor() { illegal(); }
    commit() { rec(this, 'OffscreenCanvasRenderingContext2D'); }
  }
  defineContext(OffscreenCanvasRenderingContext2D, 'OffscreenCanvasRenderingContext2D');
  finish(OffscreenCanvasRenderingContext2D, 'OffscreenCanvasRenderingContext2D');

  // ------------------------------------------------------------ ImageBitmapRenderingContext
  // https://html.spec.whatwg.org/multipage/canvas.html#the-imagebitmaprenderingcontext-interface
  const BITMAP_RENDERERS = new WeakMap(); // context -> { canvas, r }
  class ImageBitmapRenderingContext {
    constructor() { illegal(); }
    get canvas() {
      const c = BITMAP_RENDERERS.get(this); if (!c) throw new TypeError('Illegal invocation');
      return c.canvas;
    }
    transferFromImageBitmap(bitmap) {
      const c = BITMAP_RENDERERS.get(this); if (!c) throw new TypeError('Illegal invocation');
      need(arguments, 1, 'transferFromImageBitmap', 'ImageBitmapRenderingContext');
      if (bitmap === null) { N.showBitmap(c.r.h, null); c.r.bitmapClean = true; return; }
      if (!(bitmap instanceof ImageBitmap)) throw new TypeError("Failed to execute 'transferFromImageBitmap' on 'ImageBitmapRenderingContext': parameter 1 is not of type 'ImageBitmap'.");
      const b = BITMAPS.get(bitmap);
      if (b.closed) throw domError('InvalidStateError', 'The input ImageBitmap has been detached.');
      c.r.bitmapClean = b.clean !== false;
      N.showBitmap(c.r.h, b.h);
      b.closed = true;
    }
  }
  finish(ImageBitmapRenderingContext, 'ImageBitmapRenderingContext');
  function newBitmapRenderer(canvas, r) {
    const ctx = Object.create(ImageBitmapRenderingContext.prototype);
    BITMAP_RENDERERS.set(ctx, { canvas, r });
    return ctx;
  }

  // ------------------------------------------------------------ OffscreenCanvas
  const ET = typeof G.EventTarget === 'function' ? G.EventTarget : Object;
  function offscreenBitmap(oc) {
    const r = OFFSCREEN.get(oc);
    if (!r.h) {
      r.h = N.newBitmap(r.w, r.hgt);
      if (r.placeholder) N.bind(r.h, r.placeholder);
      // Transferred from a placeholder <canvas> of another thread: its
      // frames are presented there.
      if (r.link) N.attachLink(r.h, r.link);
    }
    return r;
  }
  function offscreenResize(r, w, h) {
    r.w = w; r.hgt = h;
    if (isWebGL(r)) { G.__rustomiumWebGL.resize(r.ctx, w, h); return; }
    if (r.h) N.resize(r.h, r.w, r.hgt);
    if (r.ctx && CTX.has(r.ctx)) resetJsState(CTX.get(r.ctx));
  }
  class OffscreenCanvas extends ET {
    constructor(width, height) {
      need(arguments, 2, 'constructor', 'OffscreenCanvas');
      const w = enforce(width, 'The width', true);
      const h = enforce(height, 'The height', true);
      super();
      OFFSCREEN.set(this, { h: null, w, hgt: h, ctx: null, mode: null, detached: false, placeholder: null });
    }
    get width() { const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation'); return r.w; }
    set width(v) {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      offscreenResize(r, enforce(v, 'The width', true), r.hgt);
    }
    get height() { const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation'); return r.hgt; }
    set height(v) {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      offscreenResize(r, r.w, enforce(v, 'The height', true));
    }
    getContext(contextId, options = undefined) {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      need(arguments, 1, 'getContext', 'OffscreenCanvas');
      const id = String(contextId);
      if (!['2d', 'bitmaprenderer', 'webgl', 'webgl2', 'webgpu'].includes(id)) {
        throw new TypeError(`Failed to execute 'getContext' on 'OffscreenCanvas': The provided value '${id}' is not a valid enum value of type OffscreenRenderingContextType.`);
      }
      if (r.detached) throw domError('InvalidStateError', 'OffscreenCanvas object is detached.');
      if (r.mode && r.mode !== id) return null;
      if (id === 'webgl' || id === 'webgl2') {
        if (!r.ctx) {
          const W = G.__rustomiumWebGL;
          // The frames of a transferred <canvas> of this thread are
          // painted by the placeholder element; one of another thread
          // gets snapshots through its link.
          const ctx = W ? W.create(this, id === 'webgl2', options, r.placeholder || null, r.link || 0) : null;
          if (!ctx) return null;
          r.ctx = ctx;
          r.mode = id;
        }
        return r.ctx;
      }
      if (id === 'bitmaprenderer') {
        if (!r.ctx) {
          offscreenBitmap(this);
          r.ctx = newBitmapRenderer(this, r);
          r.mode = id;
        }
        return r.ctx;
      }
      if (id !== '2d') return null;
      contextOptions(options);
      if (!r.ctx) {
        offscreenBitmap(this);
        r.ctx = newContext(OffscreenCanvasRenderingContext2D, this, r.h, false, options);
        r.mode = '2d';
      }
      return r.ctx;
    }
    transferToImageBitmap() {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      if (r.detached) throw domError('InvalidStateError', 'Cannot transfer an ImageBitmap from a detached OffscreenCanvas.');
      if (!r.ctx) throw domError('InvalidStateError', 'Cannot transfer an ImageBitmap from an OffscreenCanvas with no context.');
      if (r.w === 0 || r.hgt === 0) throw domError('InvalidStateError', 'The OffscreenCanvas has no pixels.');
      if (isWebGL(r)) {
        // The drawing buffer becomes the bitmap; a new (cleared) one
        // replaces it unless preserveDrawingBuffer.
        const bh = webglBitmap(r) || N.bitmapFromData(new ArrayBuffer(r.w * r.hgt * 4), 0, r.w, r.hgt);
        G.__rustomiumWebGL.commit(r.ctx);
        return new ImageBitmap(KEY, bh, r.w, r.hgt, true);
      }
      const h = N.transferToBitmap(r.h);
      if (CTX.has(r.ctx)) resetJsState(CTX.get(r.ctx));
      return new ImageBitmap(KEY, h, r.w, r.hgt, recordClean(r));
    }
    convertToBlob(options = undefined) {
      const r = OFFSCREEN.get(this);
      return new Promise((resolve, reject) => {
        if (!r) throw new TypeError('Illegal invocation');
        if (r.detached) throw domError('InvalidStateError', 'The OffscreenCanvas is detached.');
        if (r.w === 0 || r.hgt === 0) throw domError('IndexSizeError', 'The OffscreenCanvas has no pixels.');
        if (!recordClean(r)) throw securityError();
        let type = 'image/png', quality;
        if (options !== undefined && options !== null && typeof options === 'object') {
          if (options.type !== undefined) type = String(options.type).toLowerCase();
          if (options.quality !== undefined) quality = +options.quality;
        }
        const src = isWebGL(r) ? webglBitmap(r) : offscreenBitmap(this).h;
        const enc = N.encode(src, r.w, r.hgt, type, quality);
        if (!enc) throw domError('EncodingError', 'The canvas could not be encoded.');
        resolve(new G.Blob([enc[0]], { type: enc[1] }));
      });
    }
  }
  for (const ev of ['contextlost', 'contextrestored']) {
    const store = new WeakMap();
    def(OffscreenCanvas.prototype, 'on' + ev, {
      get() { return store.get(this) || null; },
      set(v) {
        const old = store.get(this);
        if (old) this.removeEventListener(ev, old);
        if (typeof v === 'function') { store.set(this, v); this.addEventListener(ev, v); } else store.delete(this);
      },
    });
  }
  finish(OffscreenCanvas, 'OffscreenCanvas');

  // ------------------------------------------------------------ HTMLCanvasElement
  if (G.HTMLCanvasElement) {
    const CP = G.HTMLCanvasElement.prototype;
    const el = (o) => {
      if (!(o instanceof G.HTMLCanvasElement)) throw new TypeError('Illegal invocation');
      return o;
    };
    for (const [name, dflt] of [['width', 300], ['height', 150]]) {
      def(CP, name, {
        get() { return attrDim(el(this), name, dflt); },
        set(v) {
          const e = el(this);
          const r = elementRecord(e);
          if (r.offscreen) throw domError('InvalidStateError', 'Cannot resize canvas after call to transferControlToOffscreen().');
          let n = Number(v) >>> 0;
          if (n > 0x7fffffff) n = dflt;
          e.setAttribute(name, String(n));
          // Setting the dimensions (even unchanged) clears the bitmap.
          const [w, h] = elementSize(e);
          if (r.h || isWebGL(r)) resizeRecord(r, w, h);
        },
      });
    }
    def(CP, 'getContext', {
      writable: true,
      value: function getContext(contextId, options = undefined) {
        const e = el(this);
        if (arguments.length < 1) throw new TypeError("Failed to execute 'getContext' on 'HTMLCanvasElement': 1 argument required, but only 0 present.");
        const id = String(contextId);
        const r = elementRecord(e);
        if (r.offscreen) throw domError('InvalidStateError', 'Cannot get a context after transferControlToOffscreen().');
        if (id === '2d') {
          contextOptions(options);
          if (r.mode && r.mode !== '2d') return null;
          if (!r.ctx) {
            elementBitmap(e);
            r.ctx = newContext(CanvasRenderingContext2D, e, r.h, true, options);
            r.mode = '2d';
          }
          return r.ctx;
        }
        if (id === 'bitmaprenderer') {
          if (r.mode && r.mode !== id) return null;
          if (!r.ctx) {
            elementBitmap(e);
            r.ctx = newBitmapRenderer(e, r);
            r.mode = id;
          }
          return r.ctx;
        }
        if (id === 'webgl' || id === 'experimental-webgl' || id === 'webgl2') {
          const mode = id === 'webgl2' ? 'webgl2' : 'webgl';
          if (r.mode && r.mode !== mode) return null;
          if (!r.ctx) {
            const W = G.__rustomiumWebGL;
            const ctx = W ? W.create(e, mode === 'webgl2', options) : null;
            if (!ctx) return null;
            const [w, h] = elementSize(e);
            r.w = w; r.hgt = h;
            r.ctx = ctx;
            r.mode = mode;
          }
          return r.ctx;
        }
        return null;
      },
    });
    def(CP, 'toDataURL', {
      writable: true,
      value: function toDataURL(type = undefined, quality) {
        const e = el(this);
        const r = elementRecord(e);
        if (!recordClean(r)) throw securityError();
        const [w, h] = elementSize(e);
        if (w === 0 || h === 0) return 'data:,';
        const t = type === undefined ? 'image/png' : String(type).toLowerCase();
        const src = isWebGL(r) ? webglBitmap(r) : (r.h ? elementBitmap(e).h : null);
        return N.dataUrl(src, w, h, t, typeof quality === 'number' ? quality : undefined);
      },
    });
    def(CP, 'toBlob', {
      writable: true,
      value: function toBlob(callback, type = undefined, quality) {
        const e = el(this);
        if (arguments.length < 1) throw new TypeError("Failed to execute 'toBlob' on 'HTMLCanvasElement': 1 argument required, but only 0 present.");
        if (typeof callback !== 'function') throw new TypeError("Failed to execute 'toBlob' on 'HTMLCanvasElement': The callback provided as parameter 1 is not a function.");
        const r = elementRecord(e);
        if (!recordClean(r)) throw securityError();
        const [w, h] = elementSize(e);
        const t = type === undefined ? 'image/png' : String(type).toLowerCase();
        const src = isWebGL(r) ? webglBitmap(r) : (r.h ? elementBitmap(e).h : null);
        const enc = w === 0 || h === 0 ? null : N.encode(src, w, h, t, typeof quality === 'number' ? quality : undefined);
        const blob = enc ? new G.Blob([enc[0]], { type: enc[1] }) : null;
        setTimeout(() => callback.call(undefined, blob), 0);
      },
    });
    def(CP, 'transferControlToOffscreen', {
      writable: true,
      value: function transferControlToOffscreen() {
        const e = el(this);
        const r = elementRecord(e);
        if (r.ctx || r.offscreen) throw domError('InvalidStateError', 'Cannot transfer control from a canvas that has a rendering context or was already transferred.');
        const [w, h] = elementSize(e);
        const oc = new OffscreenCanvas(w, h);
        const o = OFFSCREEN.get(oc);
        o.placeholder = e;
        r.offscreen = oc;
        return oc;
      },
    });
  }

  // ------------------------------------------------------------ structured clone
  // https://html.spec.whatwg.org/multipage/structured-data.html (ImageData
  // and ImageBitmap are serializable; ImageBitmap and OffscreenCanvas are
  // transferable). The serializers of the other preludes (workers.js,
  // frames.js, storage.js) call this hook for canvas objects; records are
  // `[tag, ...fields]` (see workers/clone.rs).
  const cloneError = (msg) => domError('DataCloneError', msg);
  const canvasClone = {
    // Fields of a serialized canvas object, or null if `v` is none.
    serialize(v, transferred) {
      if (v instanceof ImageData) {
        const d = imageDataRecord(v);
        if (d.data.buffer.detached) throw cloneError('An ImageData with a detached buffer could not be cloned.');
        const bytes = d.data.buffer.slice(d.data.byteOffset, d.data.byteOffset + d.data.byteLength);
        return ['imgdata', d.w, d.h, d.colorSpace, bytes];
      }
      if (v instanceof ImageBitmap) {
        const b = BITMAPS.get(v);
        if (b.closed) throw cloneError('An ImageBitmap is detached and could not be cloned.');
        if (b.clean === false) throw cloneError('An ImageBitmap with cross-origin data could not be cloned.');
        return ['imgbmp', b.w, b.hgt, N.bitmapPixels(b.h)];
      }
      if (v instanceof OffscreenCanvas) {
        const r = OFFSCREEN.get(v);
        if (!transferred) throw cloneError('An OffscreenCanvas could not be cloned because it was not transferred.');
        const link = r.placeholder ? N.placeholderLink(r.placeholder) : (r.link || 0);
        return ['offscreen', r.w, r.hgt, link];
      }
      return null;
    },
    transferable(v) { return v instanceof ImageBitmap || v instanceof OffscreenCanvas; },
    // Checks an entry of a transfer list (before anything is serialized).
    checkTransfer(v) {
      if (v instanceof ImageBitmap) {
        if (BITMAPS.get(v).closed) throw cloneError('An ImageBitmap is detached and could not be transferred.');
      } else if (v instanceof OffscreenCanvas) {
        const r = OFFSCREEN.get(v);
        if (r.detached) throw cloneError('An OffscreenCanvas is detached and could not be transferred.');
        if (r.ctx) throw domError('InvalidStateError', 'An OffscreenCanvas with a rendering context could not be transferred.');
      }
    },
    // Detaches a transferred object in the sending realm.
    detach(v) {
      if (v instanceof ImageBitmap) {
        const b = BITMAPS.get(v);
        b.closed = true;
        N.closeBitmap(b.h);
      } else if (v instanceof OffscreenCanvas) {
        const r = OFFSCREEN.get(v);
        r.detached = true;
        r.w = 0; r.hgt = 0;
      }
    },
    deserialize(tag, f) {
      switch (tag) {
        case 'imgdata': return makeImageData(f[0], f[1], f[3], f[2]);
        case 'imgbmp': {
          const h = N.bitmapFromPixels(f[2], f[0], f[1]);
          if (!h) throw cloneError('The ImageBitmap could not be allocated.');
          return new ImageBitmap(KEY, h, f[0], f[1]);
        }
        case 'offscreen': {
          const oc = new OffscreenCanvas(f[0], f[1]);
          OFFSCREEN.get(oc).link = f[2] || 0;
          return oc;
        }
        default: throw cloneError('Invalid serialized data.');
      }
    },
  };
  // For the WebGL prelude: texImage2D sources.
  Object.defineProperty(G, '__rustomiumCanvasBridge', {
    value: { source: (image, method) => imageSource(image, method, 'WebGLRenderingContext') },
    configurable: true, enumerable: false, writable: false,
  });
  Object.defineProperty(G, '__rustomiumCanvasClone', { value: canvasClone, configurable: true, enumerable: false, writable: false });

  global('CanvasRenderingContext2D', CanvasRenderingContext2D);
  global('OffscreenCanvasRenderingContext2D', OffscreenCanvasRenderingContext2D);
  global('OffscreenCanvas', OffscreenCanvas);
  global('ImageBitmapRenderingContext', ImageBitmapRenderingContext);
  global('CanvasGradient', CanvasGradient);
  global('CanvasPattern', CanvasPattern);
  global('TextMetrics', TextMetrics);
  global('ImageData', ImageData);
  global('ImageBitmap', ImageBitmap);
  global('Path2D', Path2D);
  global('CanvasFilter', CanvasFilter);
  Object.defineProperty(G, 'createImageBitmap', { value: createImageBitmap, writable: true, configurable: true, enumerable: true });
})
