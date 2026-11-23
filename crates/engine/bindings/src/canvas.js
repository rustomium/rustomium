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
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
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
  const finish = (C, name) => {
    const P = C.prototype;
    for (const k of Object.getOwnPropertyNames(P)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(P, k);
      d.enumerable = true;
      Object.defineProperty(P, k, d);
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
  const IMAGEDATA = new WeakMap(); // ImageData -> { w, h, data }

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
    if (r.h) N.resize(r.h, w, h);
    if (r.ctx) resetJsState(CTX.get(r.ctx));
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
  const mentionsCurrent = (s) => /currentcolor/i.test(s);

  // Re-sends a gradient or pattern style whose object changed since it
  // was set (gradients are live objects).
  function sync(c) {
    const s = c.s;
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

  // An image source: [nativeSource, width, height] or null when nothing is
  // drawn; throws for unusable sources.
  function imageSource(image, method, iface) {
    if (G.HTMLCanvasElement && image instanceof G.HTMLCanvasElement) {
      const r = elementRecord(image);
      if (r.offscreen) throw domError('InvalidStateError', 'The canvas has been transferred to an OffscreenCanvas.');
      const [w, h] = elementSize(image);
      if (w === 0 || h === 0) throw domError('InvalidStateError', 'The source canvas has no pixels.');
      return [elementBitmap(image).h, w, h];
    }
    if (G.OffscreenCanvas && image instanceof OffscreenCanvas) {
      const r = OFFSCREEN.get(image);
      if (r.detached) throw domError('InvalidStateError', 'The OffscreenCanvas is detached.');
      if (r.w === 0 || r.hgt === 0) throw domError('InvalidStateError', 'The source canvas has no pixels.');
      return [offscreenBitmap(image).h, r.w, r.hgt];
    }
    if (image instanceof ImageBitmap) {
      const b = BITMAPS.get(image);
      if (!b || b.closed) throw domError('InvalidStateError', 'The ImageBitmap is closed.');
      return [b.h, b.w, b.hgt];
    }
    const isImg = (G.HTMLImageElement && image instanceof G.HTMLImageElement) ||
      (G.SVGImageElement && image instanceof G.SVGImageElement);
    if (isImg) {
      const info = N.sourceInfo(image);
      if (info[0] === 2) throw domError('InvalidStateError', 'The image is in a broken state.');
      if (info[0] === 0) return null;
      return [image, info[1], info[2]];
    }
    if ((G.HTMLVideoElement && image instanceof G.HTMLVideoElement) || (G.VideoFrame && image instanceof G.VideoFrame)) {
      return null;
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
    constructor(key, h) {
      if (key !== KEY) illegal();
      PATTERNS.set(this, { h, ver: 1 });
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

  // ------------------------------------------------------------ TextMetrics
  const METRIC_NAMES = ['width', 'actualBoundingBoxLeft', 'actualBoundingBoxRight', 'fontBoundingBoxAscent',
    'fontBoundingBoxDescent', 'actualBoundingBoxAscent', 'actualBoundingBoxDescent', 'emHeightAscent',
    'emHeightDescent', 'hangingBaseline', 'alphabeticBaseline', 'ideographicBaseline'];
  const METRICS = new WeakMap();
  class TextMetrics {
    constructor(key, values) {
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
    constructor(a, b, c, d) {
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
      IMAGEDATA.set(this, { w, h, data, colorSpace });
    }
  }
  for (const [name, f] of [['width', (r) => r.w], ['height', (r) => r.h], ['data', (r) => r.data],
    ['colorSpace', (r) => r.colorSpace], ['pixelFormat', () => 'rgba-unorm8']]) {
    def(ImageData.prototype, name, {
      get() {
        const r = IMAGEDATA.get(this);
        if (!r) throw new TypeError('Illegal invocation');
        return f(r);
      },
    });
  }
  finish(ImageData, 'ImageData');
  const makeImageData = (w, h, buffer, colorSpace) => {
    const data = buffer ? new Uint8ClampedArray(buffer) : new Uint8ClampedArray(w * h * 4);
    const d = Object.create(ImageData.prototype);
    IMAGEDATA.set(d, { w, h, data, colorSpace: colorSpace || 'srgb' });
    return d;
  };

  // ------------------------------------------------------------ ImageBitmap
  class ImageBitmap {
    constructor(key, h, w, hgt) {
      if (key !== KEY) illegal();
      BITMAPS.set(this, { h, w, hgt, closed: false });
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
        const r = IMAGEDATA.get(image);
        if (r.data.buffer.detached) throw domError('InvalidStateError', 'The ImageData has been detached.');
        src = [N.bitmapFromData(r.data.buffer, r.data.byteOffset, r.w, r.h), r.w, r.h];
      } else if (G.Blob && image instanceof G.Blob) {
        reject(domError('InvalidStateError', 'Decoding images from a Blob is not supported.'));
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
      resolve(new ImageBitmap(KEY, h, sw, sh));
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
    addPath(path, transform) {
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
  function parseSpacing(v, fontPx) {
    const m = /^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(px|em|rem|pt|pc|in|cm|mm|q|ex|ch)?\s*$/i.exec(v);
    if (!m) return null;
    const n = +m[1];
    const u = (m[2] || '').toLowerCase();
    if (!u && n !== 0) return null;
    const k = { '': 1, px: 1, em: fontPx, rem: 10, pt: 4 / 3, pc: 16, in: 96, cm: 96 / 2.54, mm: 96 / 25.4, q: 96 / 101.6, ex: fontPx / 2, ch: fontPx / 2 }[u];
    return [`${n}${u || 'px'}`, n * k];
  }
  const fontPx = (font) => { const m = /([\d.]+)px/.exec(font); return m ? +m[1] : 10; };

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
      c.s = c.stack.pop();
      N.restore(c.h);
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
      attr(name, function () { return r(this).s[name]; }, function (v) {
        const c = r(this);
        const g = (v instanceof CanvasGradient && GRADS.get(v)) || (v instanceof CanvasPattern && PATTERNS.get(v));
        if (g) {
          c.s[name] = v;
          c.s[verKey] = g.ver;
          N.set(c.h, paintKey, g.h);
          return;
        }
        const s = String(v);
        const out = N.set(c.h, colorKey, s, mentionsCurrent(s) ? currentColorOf(c) : null);
        if (out !== null) { c.s[name] = out; c.s[verKey] = 0; }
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
      return h ? new CanvasPattern(KEY, h) : null;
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
    attr('filter', function () { return r(this).s.filter; }, function (v) {
      const c = r(this); const s = String(v).trim();
      if (s === '' || /[;{}]/.test(s)) return;
      c.s.filter = s;
    });

    // rectangles
    for (const [name, op] of [['clearRect', 2], ['fillRect', 0], ['strokeRect', 1]]) {
      m(name, {
        [name](x, y, w, h) {
          const c = r(this); need(arguments, 4, name, iface);
          if (op !== 2) sync(c);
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
    m('fill', function fill(a, b) { const c = r(this); const [p, eo] = pathArgs(arguments, 'fill'); sync(c); N.draw(c.h, 0, p, eo); });
    m('stroke', function stroke(path) {
      const c = r(this);
      let p = null;
      if (arguments.length > 0) p = pathHandle(path, 'stroke', iface);
      sync(c);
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
      sync(c);
      N.set(c.h, 'rtl', resolvedRtl(c));
      N.text(c.h, String(text), +x, +y, arguments.length > 3 && maxWidth !== undefined ? +maxWidth : undefined, false);
    });
    m('strokeText', function strokeText(text, x, y, maxWidth) {
      const c = r(this); need(arguments, 3, 'strokeText', iface);
      sync(c);
      N.set(c.h, 'rtl', resolvedRtl(c));
      N.text(c.h, String(text), +x, +y, arguments.length > 3 && maxWidth !== undefined ? +maxWidth : undefined, true);
    });
    m('measureText', function measureText(text) {
      const c = r(this); need(arguments, 1, 'measureText', iface);
      N.set(c.h, 'rtl', resolvedRtl(c));
      return new TextMetrics(KEY, N.measure(c.h, String(text)));
    });
    attr('font', function () { return r(this).s.font; }, function (v) {
      const c = r(this); const s = String(v);
      let base = 10;
      if (/(em|%|larger|smaller|ex|ch)\b|%/i.test(s) && c.element && c.canvas.isConnected && typeof G.getComputedStyle === 'function') {
        try { base = parseFloat(G.getComputedStyle(c.canvas).fontSize) || 10; } catch (e) { /* default */ }
      }
      const out = N.set(c.h, 'font', s, base);
      if (out !== null) {
        c.s.font = out;
        // Relative spacings follow the font size.
        for (const k of ['letterSpacing']) {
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
        if (name === 'letterSpacing') N.set(c.h, 'letterSpacing', p[1]);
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
      N.drawImage(c.h, src[0], sx, sy, sw, sh, dx, dy, dw, dh);
    });
    m('createImageData', function createImageData(a, b, settings) {
      r(this); need(arguments, 1, 'createImageData', iface);
      if (arguments.length === 1) {
        if (!(a instanceof ImageData)) throw new TypeError(`Failed to execute 'createImageData' on '${iface}': parameter 1 is not of type 'ImageData'.`);
        const d = IMAGEDATA.get(a);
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
      const d = IMAGEDATA.get(data);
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

  // ------------------------------------------------------------ OffscreenCanvas
  const ET = typeof G.EventTarget === 'function' ? G.EventTarget : Object;
  function offscreenBitmap(oc) {
    const r = OFFSCREEN.get(oc);
    if (!r.h) {
      r.h = N.newBitmap(r.w, r.hgt);
      if (r.placeholder) N.bind(r.h, r.placeholder);
    }
    return r;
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
      const w = enforce(v, 'The width', true);
      r.w = w;
      if (r.h) N.resize(r.h, r.w, r.hgt);
      if (r.ctx) resetJsState(CTX.get(r.ctx));
    }
    get height() { const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation'); return r.hgt; }
    set height(v) {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      r.hgt = enforce(v, 'The height', true);
      if (r.h) N.resize(r.h, r.w, r.hgt);
      if (r.ctx) resetJsState(CTX.get(r.ctx));
    }
    getContext(contextId, options) {
      const r = OFFSCREEN.get(this); if (!r) throw new TypeError('Illegal invocation');
      need(arguments, 1, 'getContext', 'OffscreenCanvas');
      const id = String(contextId);
      if (!['2d', 'bitmaprenderer', 'webgl', 'webgl2', 'webgpu'].includes(id)) {
        throw new TypeError(`Failed to execute 'getContext' on 'OffscreenCanvas': The provided value '${id}' is not a valid enum value of type OffscreenRenderingContextType.`);
      }
      if (r.detached) throw domError('InvalidStateError', 'OffscreenCanvas object is detached.');
      contextOptions(options);
      if (r.mode && r.mode !== id) return null;
      if (id !== '2d') return null;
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
      const h = N.transferToBitmap(r.h);
      resetJsState(CTX.get(r.ctx));
      return new ImageBitmap(KEY, h, r.w, r.hgt);
    }
    convertToBlob(options) {
      const r = OFFSCREEN.get(this);
      return new Promise((resolve, reject) => {
        if (!r) throw new TypeError('Illegal invocation');
        if (r.detached) throw domError('InvalidStateError', 'The OffscreenCanvas is detached.');
        if (r.w === 0 || r.hgt === 0) throw domError('IndexSizeError', 'The OffscreenCanvas has no pixels.');
        const buf = N.png(r.h, r.w, r.hgt);
        if (!buf) throw domError('EncodingError', 'The canvas could not be encoded.');
        resolve(new G.Blob([buf], { type: 'image/png' }));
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
          if (r.h) resizeRecord(r, w, h);
        },
      });
    }
    def(CP, 'getContext', {
      writable: true,
      value: function getContext(contextId, options) {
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
        return null;
      },
    });
    def(CP, 'toDataURL', {
      writable: true,
      value: function toDataURL(type, quality) {
        const e = el(this);
        const r = elementRecord(e);
        const [w, h] = elementSize(e);
        if (w === 0 || h === 0) return 'data:,';
        return N.dataUrl(r.h ? elementBitmap(e).h : null, w, h);
      },
    });
    def(CP, 'toBlob', {
      writable: true,
      value: function toBlob(callback, type, quality) {
        const e = el(this);
        if (arguments.length < 1) throw new TypeError("Failed to execute 'toBlob' on 'HTMLCanvasElement': 1 argument required, but only 0 present.");
        if (typeof callback !== 'function') throw new TypeError("Failed to execute 'toBlob' on 'HTMLCanvasElement': The callback provided as parameter 1 is not a function.");
        const r = elementRecord(e);
        const [w, h] = elementSize(e);
        const buf = w === 0 || h === 0 ? null : N.png(r.h ? elementBitmap(e).h : null, w, h);
        const blob = buf ? new G.Blob([buf], { type: 'image/png' }) : null;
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

  global('CanvasRenderingContext2D', CanvasRenderingContext2D);
  global('OffscreenCanvasRenderingContext2D', OffscreenCanvasRenderingContext2D);
  global('OffscreenCanvas', OffscreenCanvas);
  global('CanvasGradient', CanvasGradient);
  global('CanvasPattern', CanvasPattern);
  global('TextMetrics', TextMetrics);
  global('ImageData', ImageData);
  global('ImageBitmap', ImageBitmap);
  global('Path2D', Path2D);
  Object.defineProperty(G, 'createImageBitmap', { value: createImageBitmap, writable: true, configurable: true, enumerable: true });
})
