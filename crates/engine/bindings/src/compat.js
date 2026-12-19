// Web-compatibility layer (see compat.rs): small Web APIs that real sites
// assume exist and whose absence throws during start-up, taking whole
// applications down (`new Image()`, `SVGElement`, `Blob`, `performance.timing`,
// `element.animate()`, ...). Each piece follows its specification for the
// commonly used surface; deeper behaviour is documented where it is
// approximated. Runs once per window realm after the other preludes and
// receives its natives as `N`.
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const missing = (name) => !Object.prototype.hasOwnProperty.call(G, name);
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const SVG_NS = 'http://www.w3.org/2000/svg';
  const kebab = (p) => (p === 'cssFloat' ? 'float' : p.startsWith('--') ? p : p.replace(/[A-Z]/g, (c) => '-' + c.toLowerCase()));

  // ------------------------------------------------------------ navigator.plugins, BarProp, StyleSheet, screen.orientation
  // https://html.spec.whatwg.org/multipage/system-state.html#pdf-viewing-support
  // The built-in PDF viewer (`pdfViewerEnabled` is true): `plugins` is the
  // fixed list of five "PDF Viewer" plugins and `mimeTypes` holds
  // application/pdf and text/pdf, the same objects on every access.
  if (G.Navigator && missing('PluginArray')) {
    const slots = new WeakMap();
    const self = (o, C) => {
      const s = slots.get(o);
      if (!s || s.kind !== C) throw new TypeError('Illegal invocation');
      return s;
    };
    const iface = (name) => {
      const C = class { constructor() { illegal(); } };
      Object.defineProperty(C, 'name', { value: name });
      Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
      global(name, C);
      return C;
    };
    // A legacy platform object with indexed and (unenumerable) named
    // properties over `items`, named by `key`.
    const list = (C, items, key, extra) => {
      const o = Object.create(C.prototype);
      slots.set(o, Object.assign({ kind: C, items, key }, extra));
      items.forEach((it, i) => Object.defineProperty(o, i, { value: it, writable: false, enumerable: true, configurable: true }));
      for (const it of items) {
        const k = key(it);
        if (!(k in o)) Object.defineProperty(o, k, { value: it, writable: false, enumerable: false, configurable: true });
      }
      return o;
    };
    const listMethods = (C) => {
      const P = C.prototype;
      getter(P, 'length', function () { return self(this, C).items.length; });
      method(P, 'item', function item(index) {
        const s = self(this, C);
        return s.items[index >>> 0] || null;
      });
      method(P, 'namedItem', function namedItem(name) {
        const s = self(this, C);
        name = String(name);
        return s.items.find((it) => s.key(it) === name) || null;
      });
      method(P, Symbol.iterator, Array.prototype.values);
    };
    const PluginArray = iface('PluginArray');
    const Plugin = iface('Plugin');
    const MimeTypeArray = iface('MimeTypeArray');
    const MimeType = iface('MimeType');
    listMethods(PluginArray);
    listMethods(Plugin);
    listMethods(MimeTypeArray);
    method(PluginArray.prototype, 'refresh', function refresh() { self(this, PluginArray); });
    const PDF = 'Portable Document Format';
    for (const [n, f] of [['name', 'name'], ['description', 'description'], ['filename', 'filename']]) {
      getter(Plugin.prototype, n, function () { return self(this, Plugin)[f]; });
    }
    for (const n of ['type', 'description', 'suffixes', 'enabledPlugin']) {
      getter(MimeType.prototype, n, function () { return self(this, MimeType)[n]; });
    }
    // Per realm (each window has its own objects).
    const mimes = ['application/pdf', 'text/pdf'].map((type) => {
      const m = Object.create(MimeType.prototype);
      slots.set(m, { kind: MimeType, type, description: PDF, suffixes: 'pdf', enabledPlugin: null });
      return m;
    });
    const plugins = list(
      PluginArray,
      ['PDF Viewer', 'Chrome PDF Viewer', 'Chromium PDF Viewer', 'Microsoft Edge PDF Viewer', 'WebKit built-in PDF']
        .map((name) => list(Plugin, mimes, (m) => slots.get(m).type, { name, description: PDF, filename: 'internal-pdf-viewer' })),
      (p) => slots.get(p).name,
    );
    for (const m of mimes) slots.get(m).enabledPlugin = plugins[0];
    const mimeTypes = list(MimeTypeArray, mimes, (m) => slots.get(m).type);
    if (!('plugins' in Navigator.prototype)) getter(Navigator.prototype, 'plugins', function () { return plugins; });
    if (!('mimeTypes' in Navigator.prototype)) getter(Navigator.prototype, 'mimeTypes', function () { return mimeTypes; });
    if (!('javaEnabled' in Navigator.prototype)) method(Navigator.prototype, 'javaEnabled', function javaEnabled() { return false; });
  }
  // https://html.spec.whatwg.org/multipage/nav-history-apis.html#barprop
  if (typeof G.Window === 'function' && missing('BarProp')) {
    class BarProp { constructor() { illegal(); } }
    getter(BarProp.prototype, 'visible', function () { return true; });
    Object.defineProperty(BarProp.prototype, Symbol.toStringTag, { value: 'BarProp', configurable: true });
    global('BarProp', BarProp);
    for (const n of ['locationbar', 'menubar', 'personalbar', 'scrollbars', 'statusbar', 'toolbar']) {
      if (n in G) continue;
      const bar = Object.create(BarProp.prototype);
      Object.defineProperty(G, n, { get() { return bar; }, configurable: true, enumerable: true });
    }
  }
  // https://drafts.csswg.org/cssom/#the-stylesheet-interface
  if (G.CSSStyleSheet && missing('StyleSheet')) {
    const base = Object.getPrototypeOf(CSSStyleSheet.prototype);
    if (base === Object.prototype) {
      class StyleSheet { constructor() { illegal(); } }
      Object.setPrototypeOf(CSSStyleSheet.prototype, StyleSheet.prototype);
      Object.setPrototypeOf(CSSStyleSheet, StyleSheet);
      Object.defineProperty(StyleSheet.prototype, Symbol.toStringTag, { value: 'StyleSheet', configurable: true });
      global('StyleSheet', StyleSheet);
    }
  }
  // https://w3c.github.io/screen-orientation/ (a desktop screen; locking
  // is not supported).
  if (G.Screen && G.EventTarget && missing('ScreenOrientation')) {
    let token = false;
    class ScreenOrientation extends EventTarget {
      constructor() { if (!token) illegal(); super(); this.onchange = null; }
      get type() { return G.screen.width >= G.screen.height ? 'landscape-primary' : 'portrait-primary'; }
      get angle() { return 0; }
      lock() { return Promise.reject(new DOMException('The page is not fullscreen.', 'NotSupportedError')); }
      unlock() {}
    }
    Object.defineProperty(ScreenOrientation.prototype, Symbol.toStringTag, { value: 'ScreenOrientation', configurable: true });
    token = true;
    const orientation = new ScreenOrientation();
    token = false;
    global('ScreenOrientation', ScreenOrientation);
    if (!('orientation' in Screen.prototype)) getter(Screen.prototype, 'orientation', function () { return orientation; });
  }

  // ------------------------------------------------------------ Image(), Audio()
  // https://html.spec.whatwg.org/multipage/embedded-content.html#dom-image
  function legacyFactory(name, iface, make) {
    if (!iface || !missing(name)) return;
    const F = function () {
      if (!new.target) throw new TypeError(`Failed to construct '${name}': Please use the 'new' operator, this DOM object constructor cannot be called as a function.`);
      const el = make.apply(null, arguments);
      if (new.target !== F && new.target.prototype) Object.setPrototypeOf(el, new.target.prototype);
      return el;
    };
    Object.defineProperty(F, 'name', { value: name });
    Object.defineProperty(F, 'length', { value: 0 });
    Object.defineProperty(F, 'prototype', { value: iface.prototype, writable: false });
    global(name, F);
  }
  legacyFactory('Image', G.HTMLImageElement, function (width, height) {
    const img = G.document.createElement('img');
    if (width !== undefined) img.setAttribute('width', String(Number(width) >>> 0));
    if (height !== undefined) img.setAttribute('height', String(Number(height) >>> 0));
    return img;
  });
  legacyFactory('Audio', G.HTMLAudioElement, function (src) {
    const a = G.document.createElement('audio');
    a.setAttribute('preload', 'auto');
    if (src !== undefined) a.setAttribute('src', String(src));
    return a;
  });

  // ------------------------------------------------------------ HTMLDocument
  // Legacy alias of Document (every document is an HTMLDocument in practice).
  if (missing('HTMLDocument') && G.Document) {
    const HTMLDocument = function HTMLDocument() { illegal(); };
    Object.defineProperty(HTMLDocument, 'prototype', { value: Document.prototype, writable: false });
    Object.setPrototypeOf(HTMLDocument, Document);
    global('HTMLDocument', HTMLDocument);
  }

  // ------------------------------------------------------------ reflected attributes
  // Members the generated bindings only stub (they warn and return defaults).
  const reflectString = (P, name, attr) => P && getter(P, name, function () {
    const v = this.getAttribute(attr);
    return v === null ? '' : v;
  }, function (v) { this.setAttribute(attr, String(v)); });
  const reflectBool = (P, name, attr) => P && getter(P, name, function () {
    return this.hasAttribute(attr);
  }, function (v) { if (v) this.setAttribute(attr, ''); else this.removeAttribute(attr); });
  if (G.HTMLElement) {
    const HP = HTMLElement.prototype;
    // https://html.spec.whatwg.org/multipage/dom.html#dom-dir (enumerated)
    getter(HP, 'dir', function () {
      const v = (this.getAttribute('dir') || '').toLowerCase();
      return v === 'ltr' || v === 'rtl' || v === 'auto' ? v : '';
    }, function (v) { this.setAttribute('dir', String(v)); });
    getter(HP, 'accessKeyLabel', function () { return ''; });
  }
  // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#dom-noncedelement-nonce
  const nonces = new WeakMap();
  for (const C of [G.HTMLElement, G.SVGElement]) {
    if (!C) continue;
    getter(C.prototype, 'nonce', function () {
      return nonces.has(this) ? nonces.get(this) : (this.getAttribute('nonce') || '');
    }, function (v) { nonces.set(this, String(v)); });
  }
  if (G.HTMLScriptElement) reflectBool(HTMLScriptElement.prototype, 'async', 'async');
  if (G.HTMLLinkElement) reflectString(HTMLLinkElement.prototype, 'as', 'as');
  // HTMLMediaElement: media.js.
  if (G.HTMLCanvasElement) {
    const dim = (name, dflt) => getter(HTMLCanvasElement.prototype, name, function () {
      const v = parseInt(this.getAttribute(name), 10);
      return v >= 0 && v <= 0x7fffffff ? v : dflt;
    }, function (v) { this.setAttribute(name, String(Number(v) >>> 0)); });
    dim('width', 300);
    dim('height', 150);
    // `getContext()`, `toDataURL()`, `toBlob()` and the bitmap-aware
    // dimension setters come with the canvas prelude (canvas.js, loaded
    // on first use).
  }

  // ------------------------------------------------------------ <img> state
  // https://html.spec.whatwg.org/multipage/embedded-content.html#dom-img-complete
  if (G.HTMLImageElement) {
    const IP = HTMLImageElement.prototype;
    const status = (img) => N.imageStatus(img); // undefined | [loaded, w, h]
    const hasSource = (img) => !!(img.getAttribute('src') || img.getAttribute('srcset'));
    getter(IP, 'naturalWidth', function () { const s = status(this); return s && s[0] ? Math.round(s[1]) : 0; });
    getter(IP, 'naturalHeight', function () { const s = status(this); return s && s[0] ? Math.round(s[2]) : 0; });
    // https://html.spec.whatwg.org/multipage/embedded-content.html#dom-img-width
    // (the rendered size when the image is being rendered; else the
    // attribute value, else the natural size).
    for (const [dim, idx] of [['width', 1], ['height', 2]]) {
      getter(IP, dim, function () {
        const view = this.isConnected && this.ownerDocument && this.ownerDocument.defaultView;
        if (view && this.getClientRects().length) {
          const used = parseFloat(view.getComputedStyle(this)[dim]);
          if (used >= 0) return Math.round(used);
        }
        const v = parseInt(this.getAttribute(dim), 10);
        if (v >= 0) return v;
        const s = status(this);
        return s && s[0] ? Math.round(s[idx]) : 0;
      }, function (v) { this.setAttribute(dim, String(Number(v) >>> 0)); });
    }
    getter(IP, 'complete', function () { return !hasSource(this) || status(this) !== undefined; });
    getter(IP, 'currentSrc', function () {
      const s = status(this);
      return s && s[0] ? this.src : (this.getAttribute('src') ? this.src : '');
    });
    method(IP, 'decode', function decode() {
      const img = this;
      return new Promise((resolve, reject) => {
        const settle = () => {
          const s = status(img);
          if (s === undefined && hasSource(img)) return false;
          if (s && s[0]) resolve();
          else reject(new DOMException('The source image cannot be decoded.', 'EncodingError'));
          return true;
        };
        if (settle()) return;
        const done = () => {
          img.removeEventListener('load', done);
          img.removeEventListener('error', done);
          settle() || reject(new DOMException('The source image cannot be decoded.', 'EncodingError'));
        };
        img.addEventListener('load', done);
        img.addEventListener('error', done);
      });
    });
  }

  // ------------------------------------------------------------ SVG elements
  // The interfaces themselves are installed natively (dom/svg.rs).
  if (G.SVGElement) {
    const SP = SVGElement.prototype;
    const datasets = new WeakMap();
    const attrName = (k) => 'data-' + String(k).replace(/[A-Z]/g, (c) => '-' + c.toLowerCase());
    const camel = (n) => n.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
    // https://html.spec.whatwg.org/multipage/dom.html#dom-dataset
    getter(SP, 'dataset', function () {
      let m = datasets.get(this);
      if (m) return m;
      const el = this;
      m = new Proxy({}, {
        get(_, k) { return typeof k === 'string' && el.hasAttribute(attrName(k)) ? el.getAttribute(attrName(k)) : undefined; },
        set(_, k, v) { if (typeof k === 'string') el.setAttribute(attrName(k), String(v)); return true; },
        deleteProperty(_, k) { if (typeof k === 'string') el.removeAttribute(attrName(k)); return true; },
        has(_, k) { return typeof k === 'string' && el.hasAttribute(attrName(k)); },
        ownKeys() {
          return Array.from(el.attributes).filter((a) => a.name.startsWith('data-')).map((a) => camel(a.name.slice(5)));
        },
        getOwnPropertyDescriptor(_, k) {
          if (typeof k !== 'string' || !el.hasAttribute(attrName(k))) return undefined;
          return { value: el.getAttribute(attrName(k)), writable: true, enumerable: true, configurable: true };
        },
      });
      datasets.set(this, m);
      return m;
    });
    getter(SP, 'tabIndex', function () {
      const v = parseInt(this.getAttribute('tabindex'), 10);
      return Number.isFinite(v) ? v : (this.localName === 'a' ? 0 : -1);
    }, function (v) { this.setAttribute('tabindex', String(Number(v) | 0)); });
    method(SP, 'focus', function focus() {});
    method(SP, 'blur', function blur() {});
    const owner = (el) => {
      for (let p = el.parentNode; p && p.nodeType === 1; p = p.parentNode) {
        if (p.namespaceURI === SVG_NS && p.localName === 'svg') return p;
        if (p.namespaceURI === SVG_NS && p.localName === 'foreignObject') return null;
      }
      return null;
    };
    getter(SP, 'ownerSVGElement', function () { return owner(this); });
    getter(SP, 'viewportElement', function () { return owner(this); });
    if (G.SVGGraphicsElement) {
      const GP = SVGGraphicsElement.prototype;
      // https://www.w3.org/TR/SVG2/types.html#__svg__SVGGraphicsElement__getBBox
      // Approximation: the rendered box relative to the nearest <svg>.
      method(GP, 'getBBox', function getBBox() {
        // Not rendered (no box): an empty box at the origin.
        if (this.getClientRects().length === 0) return new DOMRect(0, 0, 0, 0);
        const r = this.getBoundingClientRect();
        const svg = this.localName === 'svg' ? null : owner(this);
        const o = svg ? svg.getBoundingClientRect() : { left: r.left, top: r.top };
        return new DOMRect(r.left - o.left, r.top - o.top, r.width, r.height);
      });
      const ctm = (el) => {
        const r = el.getBoundingClientRect();
        return new G.DOMMatrix([1, 0, 0, 1, r.left, r.top]);
      };
      method(GP, 'getCTM', function getCTM() { return ctm(this); });
      method(GP, 'getScreenCTM', function getScreenCTM() { return ctm(this); });
    }
    if (G.SVGTextContentElement) {
      // https://www.w3.org/TR/SVG2/text.html#InterfaceSVGTextContentElement
      // Approximation: advances measured with a 2D canvas in the element's
      // computed font (SVG text has no layout boxes here); charts size their
      // labels with these (d3: `text.node().getComputedTextLength()`).
      const TP = SVGTextContentElement.prototype;
      let ctx = null;
      const rendered = (el) => {
        if (!el.isConnected) return false;
        for (let e = el; e && e.nodeType === 1; e = e.parentNode) {
          if (getComputedStyle(e).display === 'none') return false;
        }
        return true;
      };
      const font = (el) => {
        const cs = getComputedStyle(el);
        const size = cs.fontSize || '16px';
        return [cs.fontStyle, cs.fontWeight, size, cs.fontFamily || 'sans-serif'].filter(Boolean).join(' ');
      };
      const context = (el) => {
        if (!ctx) ctx = document.createElement('canvas').getContext('2d');
        if (ctx) ctx.font = font(el);
        return ctx;
      };
      const measure = (el, s) => {
        if (s === '' || !rendered(el)) return 0;
        const c = context(el);
        if (!c) return 0;
        const ls = parseFloat(getComputedStyle(el).letterSpacing);
        return c.measureText(s).width + (Number.isFinite(ls) ? ls * s.length : 0);
      };
      const chars = (el) => String(el.textContent);
      const index = (el, n, what) => {
        n = Number(n) >>> 0;
        if (n >= chars(el).length) {
          throw new DOMException(`Failed to execute '${what}' on 'SVGTextContentElement': The charnum provided (${n}) is greater than or equal to the maximum bound (${chars(el).length}).`, 'IndexSizeError');
        }
        return n;
      };
      method(TP, 'getNumberOfChars', function getNumberOfChars() { return chars(this).length; });
      // `textLength` sets the advance of the text (lengthAdjust).
      const given = (el) => {
        const v = parseFloat(el.getAttribute('textLength'));
        return /^\s*[+-]?[\d.]/.test(el.getAttribute('textLength') || '') && Number.isFinite(v) && v >= 0 ? v : null;
      };
      method(TP, 'getComputedTextLength', function getComputedTextLength() {
        const g = rendered(this) ? given(this) : null;
        return g !== null && chars(this).length > 0 ? g : measure(this, chars(this));
      });
      method(TP, 'getSubStringLength', function getSubStringLength(charnum, nchars) {
        const i = index(this, charnum, 'getSubStringLength');
        return measure(this, chars(this).substr(i, Number(nchars) >>> 0));
      });
      const origin = (el) => {
        const num = (a) => { const v = parseFloat(el.getAttribute(a)); return Number.isFinite(v) ? v : 0; };
        return [num('x'), num('y')];
      };
      method(TP, 'getStartPositionOfChar', function getStartPositionOfChar(charnum) {
        const i = index(this, charnum, 'getStartPositionOfChar');
        const [x, y] = origin(this);
        return new G.DOMPoint(x + measure(this, chars(this).slice(0, i)), y);
      });
      method(TP, 'getEndPositionOfChar', function getEndPositionOfChar(charnum) {
        const i = index(this, charnum, 'getEndPositionOfChar');
        const [x, y] = origin(this);
        return new G.DOMPoint(x + measure(this, chars(this).slice(0, i + 1)), y);
      });
      method(TP, 'getRotationOfChar', function getRotationOfChar(charnum) { index(this, charnum, 'getRotationOfChar'); return 0; });
      method(TP, 'selectSubString', function selectSubString() {});
      // The box of the text from its advances and the font's ascent and
      // descent, when layout has no box for it.
      const bbox = SVGGraphicsElement.prototype.getBBox;
      method(TP, 'getBBox', function getBBox() {
        if (this.getClientRects().length > 0 || !rendered(this)) return bbox.call(this);
        const s = chars(this);
        const c = context(this);
        const w = measure(this, s);
        const m = c ? c.measureText(s || 'x') : null;
        const size = parseFloat(getComputedStyle(this).fontSize) || 16;
        const ascent = m && Number.isFinite(m.fontBoundingBoxAscent) ? m.fontBoundingBoxAscent : size * 0.9;
        const descent = m && Number.isFinite(m.fontBoundingBoxDescent) ? m.fontBoundingBoxDescent : size * 0.25;
        let [x, y] = origin(this);
        const anchor = getComputedStyle(this).textAnchor || this.getAttribute('text-anchor');
        if (anchor === 'middle') x -= w / 2;
        else if (anchor === 'end') x -= w;
        return new DOMRect(x, y - ascent, w, ascent + descent);
      });
    }
    if (G.SVGGeometryElement) {
      method(SVGGeometryElement.prototype, 'getTotalLength', function getTotalLength() {
        const r = this.getBoundingClientRect();
        return 2 * (r.width + r.height);
      });
      method(SVGGeometryElement.prototype, 'isPointInFill', function isPointInFill() { return false; });
      method(SVGGeometryElement.prototype, 'isPointInStroke', function isPointInStroke() { return false; });
    }
    if (G.SVGSVGElement) {
      const VP = SVGSVGElement.prototype;
      method(VP, 'createSVGPoint', function createSVGPoint() { return new G.DOMPoint(); });
      method(VP, 'createSVGMatrix', function createSVGMatrix() { return new G.DOMMatrix(); });
      method(VP, 'pauseAnimations', function pauseAnimations() {});
      method(VP, 'unpauseAnimations', function unpauseAnimations() {});
      method(VP, 'getCurrentTime', function getCurrentTime() { return 0; });
    }

    // SVGTransform, SVGTransformList and the `transform`,
    // `gradientTransform` and `patternTransform` animated lists
    // (https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransform): a
    // list reflects its attribute, and changes write it back. MotionMark's
    // Suits test rotates gradients through them.
    if (missing('SVGTransform')) {
      const TYPES = { UNKNOWN: 0, MATRIX: 1, TRANSLATE: 2, SCALE: 3, ROTATE: 4, SKEWX: 5, SKEWY: 6 };
      const TT = {};
      const num = (v) => {
        const n = +v;
        if (!Number.isFinite(n)) throw new TypeError('The provided double value is non-finite.');
        return n;
      };
      const fmt = (n) => String(+(+n).toFixed(6));
      class SVGTransform {
        constructor(token) {
          if (token !== TT) throw new TypeError('Illegal constructor');
          this._type = TYPES.MATRIX; this._angle = 0; this._m = new G.DOMMatrix(); this._list = null;
          this._cx = 0; this._cy = 0;
        }
        get type() { return this._type; }
        get angle() { return this._angle; }
        get matrix() { return this._m; }
        _set(type, m, angle) {
          this._type = type; this._m = m; this._angle = angle;
          if (this._list) this._list._write();
        }
        setMatrix(m) { this._set(TYPES.MATRIX, new G.DOMMatrix([m.a, m.b, m.c, m.d, m.e, m.f]), 0); }
        setTranslate(tx, ty) { this._set(TYPES.TRANSLATE, new G.DOMMatrix([1, 0, 0, 1, num(tx), num(ty)]), 0); }
        setScale(sx, sy) { this._set(TYPES.SCALE, new G.DOMMatrix([num(sx), 0, 0, num(sy), 0, 0]), 0); }
        setRotate(angle, cx, cy) {
          const a = num(angle), x = num(cx), y = num(cy);
          const r = a * Math.PI / 180, c = Math.cos(r), sn = Math.sin(r);
          this._cx = x; this._cy = y;
          this._set(TYPES.ROTATE, new G.DOMMatrix([c, sn, -sn, c, x - c * x + sn * y, y - sn * x - c * y]), a);
        }
        setSkewX(angle) { const a = num(angle); this._set(TYPES.SKEWX, new G.DOMMatrix([1, 0, Math.tan(a * Math.PI / 180), 1, 0, 0]), a); }
        setSkewY(angle) { const a = num(angle); this._set(TYPES.SKEWY, new G.DOMMatrix([1, Math.tan(a * Math.PI / 180), 0, 1, 0, 0]), a); }
        _text() {
          const m = this._m;
          switch (this._type) {
            case TYPES.TRANSLATE: return `translate(${fmt(m.e)} ${fmt(m.f)})`;
            case TYPES.SCALE: return `scale(${fmt(m.a)} ${fmt(m.d)})`;
            case TYPES.ROTATE: return `rotate(${fmt(this._angle)} ${fmt(this._cx)} ${fmt(this._cy)})`;
            case TYPES.SKEWX: return `skewX(${fmt(this._angle)})`;
            case TYPES.SKEWY: return `skewY(${fmt(this._angle)})`;
            default: return `matrix(${[m.a, m.b, m.c, m.d, m.e, m.f].map(fmt).join(' ')})`;
          }
        }
      }
      for (const [k, v] of Object.entries(TYPES)) {
        Object.defineProperty(SVGTransform, `SVG_TRANSFORM_${k}`, { value: v, enumerable: true });
        Object.defineProperty(SVGTransform.prototype, `SVG_TRANSFORM_${k}`, { value: v, enumerable: true });
      }
      const fromText = (text) => {
        const out = [];
        const re = /(matrix|translate|scale|rotate|skewX|skewY)\s*\(([^)]*)\)/g;
        let m;
        while ((m = re.exec(String(text || '')))) {
          const a = m[2].split(/[\s,]+/).filter(Boolean).map(Number);
          if (a.some((v) => !Number.isFinite(v))) continue;
          const t = new SVGTransform(TT);
          if (m[1] === 'matrix') {
            if (a.length !== 6) continue;
            t.setMatrix({ a: a[0], b: a[1], c: a[2], d: a[3], e: a[4], f: a[5] });
          } else if (m[1] === 'translate') t.setTranslate(a[0] || 0, a[1] || 0);
          else if (m[1] === 'scale') t.setScale(a.length ? a[0] : 1, a.length > 1 ? a[1] : (a.length ? a[0] : 1));
          else if (m[1] === 'rotate') t.setRotate(a[0] || 0, a[1] || 0, a[2] || 0);
          else if (m[1] === 'skewX') t.setSkewX(a[0] || 0);
          else t.setSkewY(a[0] || 0);
          out.push(t);
        }
        return out;
      };
      class SVGTransformList {
        constructor(token, el, attr) {
          if (token !== TT) throw new TypeError('Illegal constructor');
          this._el = el; this._attr = attr; this._items = []; this._seen = null;
        }
        _sync() {
          const text = this._el.getAttribute(this._attr);
          if (text !== this._seen) {
            for (const t of this._items) t._list = null;
            this._items = fromText(text);
            for (const t of this._items) t._list = this;
            this._seen = text;
          }
          return this._items;
        }
        _write() {
          const text = this._items.map((t) => t._text()).join(' ');
          this._seen = text;
          this._el.setAttribute(this._attr, text);
        }
        _own(t) {
          if (!(t instanceof SVGTransform)) throw new TypeError("parameter 1 is not of type 'SVGTransform'.");
          if (t._list) {
            // An item of a list goes in as a copy.
            const c = new SVGTransform(TT);
            c._type = t._type; c._m = t._m; c._angle = t._angle; c._cx = t._cx; c._cy = t._cy;
            t = c;
          }
          t._list = this;
          return t;
        }
        _drop() { for (const t of this._items) t._list = null; }
        get numberOfItems() { return this._sync().length; }
        get length() { return this._sync().length; }
        _at(i) {
          const items = this._sync();
          if (!(i >= 0 && i < items.length)) throw new DOMException('The index is not in the allowed range.', 'IndexSizeError');
          return items[i];
        }
        getItem(i) { return this._at(i >>> 0); }
        clear() { this._sync(); this._drop(); this._items = []; this._write(); }
        initialize(t) { this._sync(); this._drop(); t = this._own(t); this._items = [t]; this._write(); return t; }
        appendItem(t) { this._sync(); t = this._own(t); this._items.push(t); this._write(); return t; }
        insertItemBefore(t, i) {
          this._sync(); t = this._own(t);
          this._items.splice(Math.min(i >>> 0, this._items.length), 0, t); this._write(); return t;
        }
        replaceItem(t, i) {
          const old = this._at(i >>> 0); old._list = null;
          t = this._own(t); this._items[i >>> 0] = t; this._write(); return t;
        }
        removeItem(i) {
          const old = this._at(i >>> 0);
          this._items.splice(i >>> 0, 1); old._list = null; this._write(); return old;
        }
        createSVGTransformFromMatrix(m) { const t = new SVGTransform(TT); t.setMatrix(m); return t; }
        consolidate() {
          const items = this._sync();
          if (items.length === 0) return null;
          let m = new G.DOMMatrix();
          for (const t of items) m = m.multiply(t._m);
          const t = new SVGTransform(TT); t.setMatrix(m);
          return this.initialize(t);
        }
      }
      class SVGAnimatedTransformList {
        constructor(token, list) {
          if (token !== TT) throw new TypeError('Illegal constructor');
          this._list = list;
        }
        get baseVal() { return this._list; }
        get animVal() { return this._list; }
      }
      for (const [name, value] of [['SVGTransform', SVGTransform], ['SVGTransformList', SVGTransformList], ['SVGAnimatedTransformList', SVGAnimatedTransformList]]) {
        Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
      }
      const lists = new WeakMap();
      const animated = (proto, name, attr) => {
        if (!proto || Object.prototype.hasOwnProperty.call(proto, name)) return;
        getter(proto, name, function () {
          let per = lists.get(this);
          if (!per) { per = {}; lists.set(this, per); }
          return per[attr] || (per[attr] = new SVGAnimatedTransformList(TT, new SVGTransformList(TT, this, attr)));
        });
      };
      animated(G.SVGGraphicsElement && SVGGraphicsElement.prototype, 'transform', 'transform');
      animated(G.SVGGradientElement && SVGGradientElement.prototype, 'gradientTransform', 'gradientTransform');
      animated(G.SVGPatternElement && SVGPatternElement.prototype, 'patternTransform', 'patternTransform');
      if (G.SVGSVGElement) {
        method(SVGSVGElement.prototype, 'createSVGTransform', function createSVGTransform() { return new SVGTransform(TT); });
        method(SVGSVGElement.prototype, 'createSVGTransformFromMatrix', function createSVGTransformFromMatrix(m) {
          const t = new SVGTransform(TT); t.setMatrix(m); return t;
        });
      }
    }

    // SVGAnimatedRect (`viewBox`) and SVGAnimatedPreserveAspectRatio
    // (`preserveAspectRatio`): [SameObject] views of their attribute;
    // baseVal changes write it back, animVal (no SMIL) reads the same.
    // https://svgwg.org/svg2-draft/coords.html#InterfaceSVGAnimatedRect
    if (missing('SVGAnimatedRect') && G.DOMRect) {
      const TR = {};
      const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
      const views = new WeakMap();
      // One object per (element, attribute), made on first read.
      const per = (el, key, make) => {
        let m = views.get(el);
        if (!m) { m = {}; views.set(el, m); }
        return m[key] || (m[key] = make());
      };
      const parseBox = (t) => {
        const a = String(t == null ? '' : t).trim().split(/[\s,]+/).map(Number);
        return a.length === 4 && a.every(Number.isFinite) ? a : [0, 0, 0, 0];
      };
      class SVGRect extends G.DOMRect {
        constructor(token, el, readonly) {
          if (token !== TR) throw new TypeError('Illegal constructor');
          super();
          this._el = el; this._ro = readonly; this._seen = undefined;
        }
        _sync() {
          if (!this._el) return;
          const t = this._el.getAttribute('viewBox');
          if (t !== this._seen) {
            const [x, y, w, h] = parseBox(t);
            super.x = x; super.y = y; super.width = w; super.height = h;
            this._seen = t;
          }
        }
        _set(i, v) {
          if (this._ro) throw new DOMException('The object is read-only.', 'NoModificationAllowedError');
          this._sync();
          const a = [super.x, super.y, super.width, super.height];
          a[i] = +v;
          if (!Number.isFinite(a[i])) throw new TypeError('The provided double value is non-finite.');
          if (this._el) {
            this._seen = a.join(' ');
            this._el.setAttribute('viewBox', this._seen);
          }
          super.x = a[0]; super.y = a[1]; super.width = a[2]; super.height = a[3];
        }
        get x() { this._sync(); return super.x; }
        set x(v) { this._set(0, v); }
        get y() { this._sync(); return super.y; }
        set y(v) { this._set(1, v); }
        get width() { this._sync(); return super.width; }
        set width(v) { this._set(2, v); }
        get height() { this._sync(); return super.height; }
        set height(v) { this._set(3, v); }
        get top() { this._sync(); return super.top; }
        get right() { this._sync(); return super.right; }
        get bottom() { this._sync(); return super.bottom; }
        get left() { this._sync(); return super.left; }
      }
      class SVGAnimatedRect {
        constructor(token, el) {
          if (token !== TR) throw new TypeError('Illegal constructor');
          this._el = el;
        }
        get baseVal() { return per(this._el, 'vb', () => new SVGRect(TR, this._el, false)); }
        get animVal() { return per(this._el, 'vba', () => new SVGRect(TR, this._el, true)); }
      }
      const ALIGN = ['none', 'xMinYMin', 'xMidYMin', 'xMaxYMin', 'xMinYMid', 'xMidYMid', 'xMaxYMid', 'xMinYMax', 'xMidYMax', 'xMaxYMax'];
      class SVGPreserveAspectRatio {
        constructor(token, el, readonly) {
          if (token !== TR) throw new TypeError('Illegal constructor');
          this._el = el; this._ro = readonly;
        }
        // [align (1-based, as the constants), meetOrSlice]; xMidYMid meet
        // for a missing or invalid attribute.
        _get() {
          const m = /^\s*(\w+)(?:\s+(meet|slice))?\s*$/.exec(this._el.getAttribute('preserveAspectRatio') || '');
          const i = m ? ALIGN.indexOf(m[1]) : -1;
          return i < 0 ? [6, 1] : [i + 1, m[2] === 'slice' ? 2 : 1];
        }
        _set(align, mos) {
          if (this._ro) throw new DOMException('The object is read-only.', 'NoModificationAllowedError');
          if (!(align >= 1 && align <= 10 && mos >= 1 && mos <= 2)) {
            throw new TypeError('The enumeration value provided is out of range.');
          }
          this._el.setAttribute('preserveAspectRatio', ALIGN[align - 1] + (mos === 2 ? ' slice' : ''));
        }
        get align() { return this._get()[0]; }
        set align(v) { this._set(v & 0xffff, this._get()[1]); }
        get meetOrSlice() { return this._get()[1]; }
        set meetOrSlice(v) { this._set(this._get()[0], v & 0xffff); }
      }
      const PAR = ['UNKNOWN', 'NONE', 'XMINYMIN', 'XMIDYMIN', 'XMAXYMIN', 'XMINYMID', 'XMIDYMID', 'XMAXYMID', 'XMINYMAX', 'XMIDYMAX', 'XMAXYMAX'];
      const MOS = ['UNKNOWN', 'MEET', 'SLICE'];
      for (const [list, prefix] of [[PAR, 'SVG_PRESERVEASPECTRATIO_'], [MOS, 'SVG_MEETORSLICE_']]) {
        list.forEach((k, v) => {
          for (const o of [SVGPreserveAspectRatio, SVGPreserveAspectRatio.prototype]) {
            Object.defineProperty(o, prefix + k, { value: v, enumerable: true });
          }
        });
      }
      class SVGAnimatedPreserveAspectRatio {
        constructor(token, el) {
          if (token !== TR) throw new TypeError('Illegal constructor');
          this._el = el;
        }
        get baseVal() { return per(this._el, 'par', () => new SVGPreserveAspectRatio(TR, this._el, false)); }
        get animVal() { return per(this._el, 'para', () => new SVGPreserveAspectRatio(TR, this._el, true)); }
      }
      const classes = { SVGRect, SVGAnimatedRect, SVGPreserveAspectRatio, SVGAnimatedPreserveAspectRatio };
      for (const [name, value] of Object.entries(classes)) {
        if (missing(name)) Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
      }
      const reflect = (iface, name, key, C) => {
        const proto = G[iface] && G[iface].prototype;
        if (!proto || hasOwn(proto, name)) return;
        getter(proto, name, function () { return per(this, key, () => new C(TR, this)); });
      };
      // A rect of no element (`createSVGRect()`).
      if (G.SVGSVGElement) method(SVGSVGElement.prototype, 'createSVGRect', function createSVGRect() { return new SVGRect(TR, null, false); });
      for (const iface of ['SVGSVGElement', 'SVGSymbolElement', 'SVGMarkerElement', 'SVGPatternElement', 'SVGViewElement']) {
        reflect(iface, 'viewBox', 'vbx', SVGAnimatedRect);
      }
      for (const iface of ['SVGSVGElement', 'SVGSymbolElement', 'SVGMarkerElement', 'SVGPatternElement', 'SVGViewElement', 'SVGImageElement', 'SVGFEImageElement']) {
        reflect(iface, 'preserveAspectRatio', 'parx', SVGAnimatedPreserveAspectRatio);
      }
    }
  }

  // ------------------------------------------------------------ SVG animated attributes (filters, text, foreignObject)
  // SVGAnimatedString/Enumeration/Number/Integer/Boolean/Length/NumberList
  // (https://svgwg.org/svg2-draft/types.html) for the filter elements
  // (https://drafts.fxtf.org/filter-effects/#DOMInterfaces), textPath,
  // textLength/lengthAdjust and foreignObject: [SameObject] views of their
  // attribute; baseVal writes back, animVal (no SMIL) reads the same.
  if (G.SVGElement) {
    const TA = {};
    const hasOwn = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
    const views = new WeakMap();
    const per = (el, key, make) => {
      let m = views.get(el);
      if (!m) { m = {}; views.set(el, m); }
      return m[key] || (m[key] = make());
    };
    const NUM = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/;
    const number = (s) => {
      if (s == null) return null;
      const t = String(s).trim();
      return NUM.test(t) ? Number(t) : null;
    };
    const numbers = (s) => {
      if (s == null) return null;
      const parts = String(s).trim().split(/[\s,]+/).filter(Boolean);
      const out = parts.map(number);
      return out.length && out.every((v) => v !== null) ? out : null;
    };
    const readonly = () => { throw new DOMException('The object is read-only.', 'NoModificationAllowedError'); };
    const getAttr = (el, attr) => (attr === 'href'
      ? (el.getAttribute('href') ?? el.getAttributeNS('http://www.w3.org/1999/xlink', 'href'))
      : el.getAttribute(attr));
    class SVGAnimatedString {
      constructor(t, el, attr) { if (t !== TA) illegal(); this._el = el; this._a = attr; }
      get baseVal() { return getAttr(this._el, this._a) ?? ''; }
      set baseVal(v) { this._el.setAttribute(this._a, String(v)); }
      get animVal() { return this.baseVal; }
    }
    class SVGAnimatedEnumeration {
      constructor(t, el, attr, keys, dflt) { if (t !== TA) illegal(); this._el = el; this._a = attr; this._k = keys; this._d = dflt; }
      get baseVal() {
        const v = this._el.getAttribute(this._a);
        if (v == null) return this._d;
        const i = this._k.indexOf(v.trim());
        return i < 0 ? this._d : i + 1;
      }
      set baseVal(v) {
        v = Number(v) & 0xffff;
        if (!(v >= 1 && v <= this._k.length)) throw new TypeError('The enumeration value provided is out of range.');
        this._el.setAttribute(this._a, this._k[v - 1]);
      }
      get animVal() { return this.baseVal; }
    }
    // A number, or one of the two numbers of a "x [y]" attribute (`part`
    // 0 or 1; y defaults to x).
    class SVGAnimatedNumber {
      constructor(t, el, attr, dflt, part, integer) {
        if (t !== TA) illegal();
        this._el = el; this._a = attr; this._d = dflt; this._p = part; this._i = integer;
      }
      _list() { return numbers(this._el.getAttribute(this._a)); }
      get baseVal() {
        const l = this._list();
        if (!l || l.length > 2 || (this._p === undefined && l.length !== 1)) return this._d;
        const v = this._p === 1 ? (l[1] ?? l[0]) : l[0];
        return this._i ? Math.trunc(v) : v;
      }
      set baseVal(v) {
        v = this._i ? Math.trunc(Number(v)) : Number(v);
        if (this._i ? false : !Number.isFinite(v)) throw new TypeError('The provided float value is non-finite.');
        if (this._p === undefined) { this._el.setAttribute(this._a, String(v)); return; }
        const l = this._list() || [this._d, this._d];
        const pair = [l[0], l[1] ?? l[0]];
        pair[this._p] = v;
        this._el.setAttribute(this._a, pair[0] + ' ' + pair[1]);
      }
      get animVal() { return this.baseVal; }
    }
    class SVGAnimatedInteger extends SVGAnimatedNumber {}
    class SVGAnimatedBoolean {
      constructor(t, el, attr) { if (t !== TA) illegal(); this._el = el; this._a = attr; }
      get baseVal() { return (this._el.getAttribute(this._a) || '').trim() === 'true'; }
      set baseVal(v) { this._el.setAttribute(this._a, v ? 'true' : 'false'); }
      get animVal() { return this.baseVal; }
    }
    const UNITS = ['', '', '%', 'em', 'ex', 'px', 'cm', 'mm', 'in', 'pt', 'pc'];
    // The size percentages of `attr` on `el` refer to: the nearest
    // viewport (its viewBox, else its width/height), along the axis.
    const basis = (el, attr) => {
      let vp = el && el.parentNode;
      while (vp && !(vp.namespaceURI === SVG_NS && vp.localName === 'svg')) vp = vp.parentNode;
      let w = 100, h = 100;
      if (vp) {
        const vb = numbers(vp.getAttribute('viewBox'));
        if (vb && vb.length === 4) { w = vb[2]; h = vb[3]; } else {
          const a = number(vp.getAttribute('width'));
          const b = number(vp.getAttribute('height'));
          const r = (a === null || b === null) && vp.getBoundingClientRect ? vp.getBoundingClientRect() : null;
          w = a ?? (r ? r.width : 300);
          h = b ?? (r ? r.height : 150);
        }
      }
      if (/^(x|x1|x2|cx|fx|width|rx|refX|dx|markerWidth|startOffset|textLength)$/.test(attr)) return w;
      if (/^(y|y1|y2|cy|fy|height|ry|refY|dy|markerHeight)$/.test(attr)) return h;
      return Math.sqrt((w * w + h * h) / 2);
    };
    const PX = [1, 1, 1, 16, 8, 1, 96 / 2.54, 96 / 25.4, 96, 4 / 3, 16];
    class SVGLength {
      constructor(t, el, attr, dflt, ro) {
        if (t !== TA) illegal();
        this._el = el; this._a = attr; this._d = dflt; this._ro = ro;
        if (!el) { this._v = 0; this._u = 1; }
      }
      _parse() {
        if (!this._el) return [this._v, this._u];
        const s = (this._el.getAttribute(this._a) ?? this._d ?? '0').trim();
        const m = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)(%|[a-z]+)?$/i.exec(s);
        if (!m) return [0, 1];
        const unit = (m[2] || '').toLowerCase();
        // CSS units without an SVGLength type (rem, vw, …) are "unknown".
        const u = unit ? UNITS.indexOf(unit) : 1;
        return [Number(m[1]), u < 0 ? 0 : u, unit];
      }
      _write(v, u) {
        if (this._ro) readonly();
        if (!this._el) { this._v = v; this._u = u; return; }
        this._el.setAttribute(this._a, String(v) + UNITS[u]);
      }
      get unitType() { return this._parse()[1]; }
      get valueInSpecifiedUnits() { return this._parse()[0]; }
      set valueInSpecifiedUnits(v) {
        v = Number(v);
        if (!Number.isFinite(v)) throw new TypeError('The provided float value is non-finite.');
        this._write(v, this._parse()[1]);
      }
      _px(u, unit) {
        if (u === 2) return basis(this._el, this._a) / 100;
        if (u === 0) {
          if (unit === 'rem') return parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
          if (unit === 'vw') return innerWidth / 100;
          if (unit === 'vh') return innerHeight / 100;
          return 1;
        }
        return PX[u];
      }
      get value() { const [v, u, unit] = this._parse(); return v * this._px(u, unit); }
      set value(v) {
        v = Number(v);
        if (!Number.isFinite(v)) throw new TypeError('The provided float value is non-finite.');
        const u = this._parse()[1];
        this._write(v / this._px(u), u);
      }
      get valueAsString() { const [v, u, unit] = this._parse(); return String(v) + (u === 0 ? unit || '' : UNITS[u]); }
      set valueAsString(s) {
        const m = /^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)(%|em|ex|px|cm|mm|in|pt|pc)?\s*$/i.exec(String(s));
        if (!m) throw new DOMException('The value provided is invalid.', 'SyntaxError');
        this._write(Number(m[1]), m[2] ? UNITS.indexOf(m[2].toLowerCase()) : 1);
      }
      newValueSpecifiedUnits(u, v) {
        u = Number(u) & 0xffff;
        if (!(u >= 1 && u <= 10)) throw new DOMException('The unit type is invalid.', 'NotSupportedError');
        this._write(Number(v), u);
      }
      convertToSpecifiedUnits(u) {
        u = Number(u) & 0xffff;
        if (!(u >= 1 && u <= 10)) throw new DOMException('The unit type is invalid.', 'NotSupportedError');
        const px = this.value;
        this._write(px / this._px(u), u);
      }
    }
    ['UNKNOWN', 'NUMBER', 'PERCENTAGE', 'EMS', 'EXS', 'PX', 'CM', 'MM', 'IN', 'PT', 'PC'].forEach((k, v) => {
      for (const o of [SVGLength, SVGLength.prototype]) Object.defineProperty(o, 'SVG_LENGTHTYPE_' + k, { value: v, enumerable: true });
    });
    class SVGAnimatedLength {
      constructor(t, el, attr, dflt) { if (t !== TA) illegal(); this._el = el; this._a = attr; this._d = dflt; }
      get baseVal() { return per(this._el, 'len:' + this._a, () => new SVGLength(TA, this._el, this._a, this._d, false)); }
      get animVal() { return per(this._el, 'lena:' + this._a, () => new SVGLength(TA, this._el, this._a, this._d, true)); }
    }
    class SVGNumber {
      constructor(t, v) { if (t !== TA) illegal(); this.value = v; }
    }
    class SVGNumberList {
      constructor(t, el, attr, ro) { if (t !== TA) illegal(); this._el = el; this._a = attr; this._ro = ro; }
      _items() { return numbers(this._el.getAttribute(this._a)) || []; }
      get numberOfItems() { return this._items().length; }
      get length() { return this.numberOfItems; }
      getItem(i) {
        const l = this._items();
        i = Number(i) >>> 0;
        if (i >= l.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
        return new SVGNumber(TA, l[i]);
      }
      clear() { if (this._ro) readonly(); this._el.setAttribute(this._a, ''); }
      appendItem(n) {
        if (this._ro) readonly();
        const l = this._items();
        l.push(Number(n && typeof n === 'object' ? n.value : n));
        this._el.setAttribute(this._a, l.join(' '));
        return n;
      }
    }
    class SVGAnimatedNumberList {
      constructor(t, el, attr) { if (t !== TA) illegal(); this._el = el; this._a = attr; }
      get baseVal() { return per(this._el, 'nl:' + this._a, () => new SVGNumberList(TA, this._el, this._a, false)); }
      get animVal() { return per(this._el, 'nla:' + this._a, () => new SVGNumberList(TA, this._el, this._a, true)); }
    }
    const classes = {
      SVGAnimatedString, SVGAnimatedEnumeration, SVGAnimatedNumber, SVGAnimatedInteger,
      SVGAnimatedBoolean, SVGLength, SVGAnimatedLength, SVGNumber, SVGNumberList, SVGAnimatedNumberList,
    };
    for (const [name, value] of Object.entries(classes)) {
      if (missing(name)) global(name, value);
    }
    if (missing('SVGUnitTypes')) {
      const U = class { constructor() { illegal(); } };
      ['UNKNOWN', 'USERSPACEONUSE', 'OBJECTBOUNDINGBOX'].forEach((k, v) => {
        for (const o of [U, U.prototype]) Object.defineProperty(o, 'SVG_UNIT_TYPE_' + k, { value: v, enumerable: true });
      });
      global('SVGUnitTypes', U);
    }
    const consts = (iface, prefix, names) => {
      const C = G[iface];
      if (!C) return;
      names.forEach((k, v) => {
        for (const o of [C, C.prototype]) {
          if (!hasOwn(o, prefix + k)) Object.defineProperty(o, prefix + k, { value: v, enumerable: true });
        }
      });
    };
    // The view of `kind` over attribute `attr` of `el`.
    const make = (kind, el, attr, a, b) => {
      switch (kind) {
        case 'string': return new SVGAnimatedString(TA, el, attr);
        case 'enum': return new SVGAnimatedEnumeration(TA, el, attr, a, b);
        case 'number': return new SVGAnimatedNumber(TA, el, attr, a, b, false);
        case 'integer': return new SVGAnimatedInteger(TA, el, attr, a, b, true);
        case 'boolean': return new SVGAnimatedBoolean(TA, el, attr);
        case 'length': return new SVGAnimatedLength(TA, el, attr, a);
        case 'numbers': return new SVGAnimatedNumberList(TA, el, attr);
        default: return undefined;
      }
    };
    // [kind, attribute, extra…] per property name.
    const reflectAll = (iface, props) => {
      const C = G[iface];
      if (!C) return;
      const proto = C.prototype;
      for (const name of Object.keys(props)) {
        if (hasOwn(proto, name)) continue;
        const spec = props[name];
        const kind = spec[0], attr = spec[1], a = spec[2], b = spec[3];
        getter(proto, name, function () { return per(this, 'p:' + name, () => make(kind, this, attr, a, b)); });
      }
    };
    const UNITS_KEYS = ['userSpaceOnUse', 'objectBoundingBox'];
    reflectAll('SVGFilterElement', {
      filterUnits: ['enum', 'filterUnits', UNITS_KEYS, 2],
      primitiveUnits: ['enum', 'primitiveUnits', UNITS_KEYS, 1],
      x: ['length', 'x', '-10%'], y: ['length', 'y', '-10%'],
      width: ['length', 'width', '120%'], height: ['length', 'height', '120%'],
      href: ['string', 'href'],
    });
    const PRIMITIVES = ['Blend', 'ColorMatrix', 'ComponentTransfer', 'Composite', 'ConvolveMatrix',
      'DiffuseLighting', 'DisplacementMap', 'DropShadow', 'Flood', 'GaussianBlur', 'Image', 'Merge',
      'Morphology', 'Offset', 'SpecularLighting', 'Tile', 'Turbulence'];
    for (const p of PRIMITIVES) {
      reflectAll('SVGFE' + p + 'Element', {
        x: ['length', 'x', '0%'], y: ['length', 'y', '0%'],
        width: ['length', 'width', '100%'], height: ['length', 'height', '100%'],
        result: ['string', 'result'],
      });
    }
    for (const p of ['Blend', 'ColorMatrix', 'ComponentTransfer', 'Composite', 'ConvolveMatrix',
      'DiffuseLighting', 'DisplacementMap', 'DropShadow', 'GaussianBlur', 'MergeNode', 'Morphology',
      'Offset', 'SpecularLighting', 'Tile']) {
      reflectAll('SVGFE' + p + 'Element', { in1: ['string', 'in'] });
    }
    for (const p of ['Blend', 'Composite', 'DisplacementMap']) reflectAll('SVGFE' + p + 'Element', { in2: ['string', 'in2'] });
    const BLEND = ['normal', 'multiply', 'screen', 'darken', 'lighten', 'overlay', 'color-dodge', 'color-burn',
      'hard-light', 'soft-light', 'difference', 'exclusion', 'hue', 'saturation', 'color', 'luminosity'];
    reflectAll('SVGFEBlendElement', { mode: ['enum', 'mode', BLEND, 1] });
    consts('SVGFEBlendElement', 'SVG_FEBLEND_MODE_', ['UNKNOWN', ...BLEND.map((k) => k.toUpperCase().replace('-', '_'))]);
    const CM = ['matrix', 'saturate', 'hueRotate', 'luminanceToAlpha'];
    reflectAll('SVGFEColorMatrixElement', { type: ['enum', 'type', CM, 1], values: ['numbers', 'values'] });
    consts('SVGFEColorMatrixElement', 'SVG_FECOLORMATRIX_TYPE_', ['UNKNOWN', 'MATRIX', 'SATURATE', 'HUEROTATE', 'LUMINANCETOALPHA']);
    const FUNC = ['identity', 'table', 'discrete', 'linear', 'gamma'];
    reflectAll('SVGComponentTransferFunctionElement', {
      type: ['enum', 'type', FUNC, 1], tableValues: ['numbers', 'tableValues'],
      slope: ['number', 'slope', 1], intercept: ['number', 'intercept', 0],
      amplitude: ['number', 'amplitude', 1], exponent: ['number', 'exponent', 1], offset: ['number', 'offset', 0],
    });
    consts('SVGComponentTransferFunctionElement', 'SVG_FECOMPONENTTRANSFER_TYPE_', ['UNKNOWN', ...FUNC.map((k) => k.toUpperCase())]);
    const OPS = ['over', 'in', 'out', 'atop', 'xor', 'arithmetic'];
    reflectAll('SVGFECompositeElement', {
      operator: ['enum', 'operator', OPS, 1],
      k1: ['number', 'k1', 0], k2: ['number', 'k2', 0], k3: ['number', 'k3', 0], k4: ['number', 'k4', 0],
    });
    consts('SVGFECompositeElement', 'SVG_FECOMPOSITE_OPERATOR_', ['UNKNOWN', ...OPS.map((k) => k.toUpperCase())]);
    const EDGE = ['duplicate', 'wrap', 'none'];
    reflectAll('SVGFEConvolveMatrixElement', {
      orderX: ['integer', 'order', 3, 0], orderY: ['integer', 'order', 3, 1],
      kernelMatrix: ['numbers', 'kernelMatrix'], divisor: ['number', 'divisor', 1], bias: ['number', 'bias', 0],
      targetX: ['integer', 'targetX', 0], targetY: ['integer', 'targetY', 0],
      edgeMode: ['enum', 'edgeMode', EDGE, 1],
      kernelUnitLengthX: ['number', 'kernelUnitLength', 0, 0], kernelUnitLengthY: ['number', 'kernelUnitLength', 0, 1],
      preserveAlpha: ['boolean', 'preserveAlpha'],
    });
    for (const i of ['SVGFEConvolveMatrixElement', 'SVGFEGaussianBlurElement']) consts(i, 'SVG_EDGEMODE_', ['UNKNOWN', 'DUPLICATE', 'WRAP', 'NONE']);
    reflectAll('SVGFEDiffuseLightingElement', {
      surfaceScale: ['number', 'surfaceScale', 1], diffuseConstant: ['number', 'diffuseConstant', 1],
      kernelUnitLengthX: ['number', 'kernelUnitLength', 0, 0], kernelUnitLengthY: ['number', 'kernelUnitLength', 0, 1],
    });
    reflectAll('SVGFESpecularLightingElement', {
      surfaceScale: ['number', 'surfaceScale', 1], specularConstant: ['number', 'specularConstant', 1],
      specularExponent: ['number', 'specularExponent', 1],
      kernelUnitLengthX: ['number', 'kernelUnitLength', 0, 0], kernelUnitLengthY: ['number', 'kernelUnitLength', 0, 1],
    });
    const CH = ['R', 'G', 'B', 'A'];
    reflectAll('SVGFEDisplacementMapElement', {
      scale: ['number', 'scale', 0],
      xChannelSelector: ['enum', 'xChannelSelector', CH, 4], yChannelSelector: ['enum', 'yChannelSelector', CH, 4],
    });
    consts('SVGFEDisplacementMapElement', 'SVG_CHANNEL_', ['UNKNOWN', ...CH]);
    reflectAll('SVGFEDistantLightElement', { azimuth: ['number', 'azimuth', 0], elevation: ['number', 'elevation', 0] });
    reflectAll('SVGFEPointLightElement', { x: ['number', 'x', 0], y: ['number', 'y', 0], z: ['number', 'z', 0] });
    reflectAll('SVGFESpotLightElement', {
      x: ['number', 'x', 0], y: ['number', 'y', 0], z: ['number', 'z', 0],
      pointsAtX: ['number', 'pointsAtX', 0], pointsAtY: ['number', 'pointsAtY', 0], pointsAtZ: ['number', 'pointsAtZ', 0],
      specularExponent: ['number', 'specularExponent', 1], limitingConeAngle: ['number', 'limitingConeAngle', 0],
    });
    const std = { stdDeviationX: ['number', 'stdDeviation', 0, 0], stdDeviationY: ['number', 'stdDeviation', 0, 1] };
    reflectAll('SVGFEGaussianBlurElement', Object.assign({ edgeMode: ['enum', 'edgeMode', EDGE, 3] }, std));
    reflectAll('SVGFEDropShadowElement', Object.assign({ dx: ['number', 'dx', 2], dy: ['number', 'dy', 2] }, {
      stdDeviationX: ['number', 'stdDeviation', 2, 0], stdDeviationY: ['number', 'stdDeviation', 2, 1],
    }));
    for (const i of ['SVGFEGaussianBlurElement', 'SVGFEDropShadowElement']) {
      if (G[i] && !hasOwn(G[i].prototype, 'setStdDeviation')) {
        method(G[i].prototype, 'setStdDeviation', function setStdDeviation(x, y) {
          this.setAttribute('stdDeviation', Number(x) + ' ' + Number(y));
        });
      }
    }
    reflectAll('SVGFEImageElement', { href: ['string', 'href'], crossOrigin: ['string', 'crossorigin'] });
    reflectAll('SVGFEMorphologyElement', {
      operator: ['enum', 'operator', ['erode', 'dilate'], 1],
      radiusX: ['number', 'radius', 0, 0], radiusY: ['number', 'radius', 0, 1],
    });
    consts('SVGFEMorphologyElement', 'SVG_MORPHOLOGY_OPERATOR_', ['UNKNOWN', 'ERODE', 'DILATE']);
    reflectAll('SVGFEOffsetElement', { dx: ['number', 'dx', 0], dy: ['number', 'dy', 0] });
    reflectAll('SVGFETurbulenceElement', {
      baseFrequencyX: ['number', 'baseFrequency', 0, 0], baseFrequencyY: ['number', 'baseFrequency', 0, 1],
      numOctaves: ['integer', 'numOctaves', 1], seed: ['number', 'seed', 0],
      stitchTiles: ['enum', 'stitchTiles', ['stitch', 'noStitch'], 2],
      type: ['enum', 'type', ['fractalNoise', 'turbulence'], 2],
    });
    consts('SVGFETurbulenceElement', 'SVG_TURBULENCE_TYPE_', ['UNKNOWN', 'FRACTALNOISE', 'TURBULENCE']);
    consts('SVGFETurbulenceElement', 'SVG_STITCHTYPE_', ['UNKNOWN', 'STITCH', 'NOSTITCH']);
    reflectAll('SVGTextContentElement', {
      textLength: ['length', 'textLength', '0'],
      lengthAdjust: ['enum', 'lengthAdjust', ['spacing', 'spacingAndGlyphs'], 1],
    });
    consts('SVGTextContentElement', 'LENGTHADJUST_', ['UNKNOWN', 'SPACING', 'SPACINGANDGLYPHS']);
    reflectAll('SVGTextPathElement', {
      startOffset: ['length', 'startOffset', '0'],
      method: ['enum', 'method', ['align', 'stretch'], 1],
      spacing: ['enum', 'spacing', ['auto', 'exact'], 2],
      href: ['string', 'href'],
    });
    consts('SVGTextPathElement', 'TEXTPATH_METHODTYPE_', ['UNKNOWN', 'ALIGN', 'STRETCH']);
    consts('SVGTextPathElement', 'TEXTPATH_SPACINGTYPE_', ['UNKNOWN', 'AUTO', 'EXACT']);
    const UNIT_ENUM = (dflt) => ['enum', null, UNITS_KEYS, dflt];
    for (const [iface, props] of [
      ['SVGClipPathElement', { clipPathUnits: 1 }],
      ['SVGMaskElement', { maskUnits: 2, maskContentUnits: 1 }],
      ['SVGPatternElement', { patternUnits: 2, patternContentUnits: 1 }],
      ['SVGGradientElement', { gradientUnits: 2 }],
    ]) {
      const out = {};
      for (const [name, d] of Object.entries(props)) { const e = UNIT_ENUM(d); e[1] = name; out[name] = e; }
      reflectAll(iface, out);
    }
    reflectAll('SVGGradientElement', { spreadMethod: ['enum', 'spreadMethod', ['pad', 'reflect', 'repeat'], 1] });
    consts('SVGGradientElement', 'SVG_SPREADMETHOD_', ['UNKNOWN', 'PAD', 'REFLECT', 'REPEAT']);
    reflectAll('SVGMarkerElement', { markerUnits: ['enum', 'markerUnits', ['userSpaceOnUse', 'strokeWidth'], 2] });
    consts('SVGMarkerElement', 'SVG_MARKERUNITS_', ['UNKNOWN', 'USERSPACEONUSE', 'STROKEWIDTH']);
    consts('SVGMarkerElement', 'SVG_MARKER_ORIENT_', ['UNKNOWN', 'AUTO', 'ANGLE']);
    // `orient`: auto (1), an angle (2) or auto-start-reverse (unknown).
    class OrientEnumeration extends SVGAnimatedEnumeration {
      get baseVal() {
        const v = (this._el.getAttribute('orient') || '').trim();
        return v === 'auto' ? 1 : v === 'auto-start-reverse' ? 0 : 2;
      }
      set baseVal(v) {
        v = Number(v) & 0xffff;
        if (v !== 1 && v !== 2) throw new TypeError('The enumeration value provided is out of range.');
        this._el.setAttribute('orient', v === 1 ? 'auto' : '0');
      }
    }
    if (G.SVGMarkerElement && !hasOwn(SVGMarkerElement.prototype, 'orientType')) {
      getter(SVGMarkerElement.prototype, 'orientType', function () {
        return per(this, 'p:orientType', () => new OrientEnumeration(TA, this, 'orient', [], 2));
      });
    }
    const lengths = (names, dflt = '0') => Object.fromEntries(names.map((n) => [n, ['length', n, dflt]]));
    reflectAll('SVGRectElement', lengths(['x', 'y', 'width', 'height', 'rx', 'ry']));
    reflectAll('SVGCircleElement', lengths(['cx', 'cy', 'r']));
    reflectAll('SVGEllipseElement', lengths(['cx', 'cy', 'rx', 'ry']));
    reflectAll('SVGLineElement', lengths(['x1', 'y1', 'x2', 'y2']));
    for (const i of ['SVGImageElement', 'SVGUseElement', 'SVGForeignObjectElement']) reflectAll(i, lengths(['x', 'y', 'width', 'height']));
    reflectAll('SVGSVGElement', Object.assign(lengths(['x', 'y']), lengths(['width', 'height'], '100%')));
    reflectAll('SVGForeignObjectElement', {
      x: ['length', 'x', '0'], y: ['length', 'y', '0'], width: ['length', 'width', '0'], height: ['length', 'height', '0'],
    });
  }

  // ------------------------------------------------------------ DOMMatrix, DOMPoint
  // https://drafts.fxtf.org/geometry/ (2D matrices; 3D components are kept
  // as the identity).
  if (missing('DOMMatrix')) {
    class DOMPointReadOnly {
      constructor(x = 0, y = 0, z = 0, w = 1) { this._x = +x; this._y = +y; this._z = +z; this._w = +w; }
      static fromPoint(p = {}) { return new this(p.x, p.y, p.z, p.w); }
      get x() { return this._x; }
      get y() { return this._y; }
      get z() { return this._z; }
      get w() { return this._w; }
      matrixTransform(m) {
        const t = m instanceof DOMMatrixReadOnly ? m : new DOMMatrix(m);
        return new DOMPoint(t.a * this._x + t.c * this._y + t.e, t.b * this._x + t.d * this._y + t.f, this._z, this._w);
      }
      toJSON() { return { x: this._x, y: this._y, z: this._z, w: this._w }; }
    }
    class DOMPoint extends DOMPointReadOnly {
      get x() { return this._x; } set x(v) { this._x = +v; }
      get y() { return this._y; } set y(v) { this._y = +v; }
      get z() { return this._z; } set z(v) { this._z = +v; }
      get w() { return this._w; } set w(v) { this._w = +v; }
    }
    const parseTransform = (s) => {
      // `matrix(a, b, c, d, e, f)`, `none`, or a list of translate/scale/rotate.
      let m = [1, 0, 0, 1, 0, 0];
      const str = String(s).trim();
      if (str === '' || str === 'none') return m;
      const re = /([a-zA-Z0-9]+)\(([^)]*)\)/g;
      let match;
      let any = false;
      const mul = (n) => {
        const [a, b, c, d, e, f] = m;
        m = [a * n[0] + c * n[1], b * n[0] + d * n[1], a * n[2] + c * n[3], b * n[2] + d * n[3], a * n[4] + c * n[5] + e, b * n[4] + d * n[5] + f];
      };
      while ((match = re.exec(str))) {
        any = true;
        const fn = match[1].toLowerCase();
        const args = match[2].split(/[\s,]+/).filter(Boolean).map((v) => parseFloat(v));
        const ang = (v, raw) => (/turn$/.test(raw) ? v * 2 * Math.PI : /grad$/.test(raw) ? v * Math.PI / 200 : /rad$/.test(raw) && !/grad$/.test(raw) ? v : v * Math.PI / 180);
        const raws = match[2].split(/[\s,]+/).filter(Boolean);
        if (fn === 'matrix' && args.length === 6) mul(args);
        else if (fn === 'matrix3d' && args.length === 16) mul([args[0], args[1], args[4], args[5], args[12], args[13]]);
        else if (fn === 'translate') mul([1, 0, 0, 1, args[0] || 0, args[1] || 0]);
        else if (fn === 'translatex') mul([1, 0, 0, 1, args[0] || 0, 0]);
        else if (fn === 'translatey') mul([1, 0, 0, 1, 0, args[0] || 0]);
        else if (fn === 'translate3d') mul([1, 0, 0, 1, args[0] || 0, args[1] || 0]);
        else if (fn === 'scale') mul([args[0], 0, 0, args.length > 1 ? args[1] : args[0], 0, 0]);
        else if (fn === 'scalex') mul([args[0], 0, 0, 1, 0, 0]);
        else if (fn === 'scaley') mul([1, 0, 0, args[0], 0, 0]);
        else if (fn === 'rotate' || fn === 'rotatez') {
          const r = ang(args[0] || 0, raws[0] || '');
          mul([Math.cos(r), Math.sin(r), -Math.sin(r), Math.cos(r), 0, 0]);
        } else if (fn === 'skewx') mul([1, 0, Math.tan(ang(args[0] || 0, raws[0] || '')), 1, 0, 0]);
        else if (fn === 'skewy') mul([1, Math.tan(ang(args[0] || 0, raws[0] || '')), 0, 1, 0, 0]);
      }
      if (!any) throw new DOMException(`Failed to parse '${str}'.`, 'SyntaxError');
      return m;
    };
    class DOMMatrixReadOnly {
      constructor(init) {
        let m = [1, 0, 0, 1, 0, 0];
        if (typeof init === 'string') m = parseTransform(init);
        else if (init && typeof init.length === 'number') {
          const a = Array.from(init, Number);
          if (a.length === 6) m = a;
          else if (a.length === 16) m = [a[0], a[1], a[4], a[5], a[12], a[13]];
          else throw new TypeError('Failed to construct DOMMatrix: the sequence must contain 6 or 16 elements.');
        }
        this._m = m;
      }
      static fromMatrix(o = {}) {
        if (o instanceof DOMMatrixReadOnly) return new this(o._m);
        return new this([o.a ?? o.m11 ?? 1, o.b ?? o.m12 ?? 0, o.c ?? o.m21 ?? 0, o.d ?? o.m22 ?? 1, o.e ?? o.m41 ?? 0, o.f ?? o.m42 ?? 0]);
      }
      get a() { return this._m[0]; } get b() { return this._m[1]; } get c() { return this._m[2]; }
      get d() { return this._m[3]; } get e() { return this._m[4]; } get f() { return this._m[5]; }
      get m11() { return this._m[0]; } get m12() { return this._m[1]; } get m21() { return this._m[2]; }
      get m22() { return this._m[3]; } get m41() { return this._m[4]; } get m42() { return this._m[5]; }
      get m13() { return 0; } get m14() { return 0; } get m23() { return 0; } get m24() { return 0; }
      get m31() { return 0; } get m32() { return 0; } get m33() { return 1; } get m34() { return 0; }
      get m43() { return 0; } get m44() { return 1; }
      get is2D() { return true; }
      get isIdentity() { const m = this._m; return m[0] === 1 && m[1] === 0 && m[2] === 0 && m[3] === 1 && m[4] === 0 && m[5] === 0; }
      multiply(o) {
        const n = o instanceof DOMMatrixReadOnly ? o._m : DOMMatrix.fromMatrix(o)._m;
        const [a, b, c, d, e, f] = this._m;
        return new DOMMatrix([a * n[0] + c * n[1], b * n[0] + d * n[1], a * n[2] + c * n[3], b * n[2] + d * n[3], a * n[4] + c * n[5] + e, b * n[4] + d * n[5] + f]);
      }
      translate(x = 0, y = 0) { return this.multiply(new DOMMatrix([1, 0, 0, 1, +x, +y])); }
      scale(sx = 1, sy = sx) { return this.multiply(new DOMMatrix([+sx, 0, 0, +sy, 0, 0])); }
      rotate(deg = 0) { const r = deg * Math.PI / 180; return this.multiply(new DOMMatrix([Math.cos(r), Math.sin(r), -Math.sin(r), Math.cos(r), 0, 0])); }
      inverse() {
        const [a, b, c, d, e, f] = this._m;
        const det = a * d - b * c;
        if (!det) return new DOMMatrix([NaN, NaN, NaN, NaN, NaN, NaN]);
        return new DOMMatrix([d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det]);
      }
      transformPoint(p = {}) { return new DOMPoint(p.x || 0, p.y || 0, p.z || 0, p.w ?? 1).matrixTransform(this); }
      toFloat64Array() { const [a, b, c, d, e, f] = this._m; return new Float64Array([a, b, 0, 0, c, d, 0, 0, 0, 0, 1, 0, e, f, 0, 1]); }
      toString() { return `matrix(${this._m.join(', ')})`; }
      toJSON() { const o = {}; for (const k of ['a', 'b', 'c', 'd', 'e', 'f', 'is2D', 'isIdentity']) o[k] = this[k]; return o; }
    }
    class DOMMatrix extends DOMMatrixReadOnly {
      set a(v) { this._m[0] = +v; } set b(v) { this._m[1] = +v; } set c(v) { this._m[2] = +v; }
      set d(v) { this._m[3] = +v; } set e(v) { this._m[4] = +v; } set f(v) { this._m[5] = +v; }
      get a() { return this._m[0]; } get b() { return this._m[1]; } get c() { return this._m[2]; }
      get d() { return this._m[3]; } get e() { return this._m[4]; } get f() { return this._m[5]; }
      multiplySelf(o) { this._m = this.multiply(o)._m; return this; }
      preMultiplySelf(o) { this._m = DOMMatrix.fromMatrix(o).multiply(this)._m; return this; }
      translateSelf(x, y) { this._m = this.translate(x, y)._m; return this; }
      scaleSelf(x, y) { this._m = this.scale(x, y)._m; return this; }
      rotateSelf(d) { this._m = this.rotate(d)._m; return this; }
      invertSelf() { this._m = this.inverse()._m; return this; }
      setMatrixValue(s) { this._m = parseTransform(s); return this; }
    }
    global('DOMPointReadOnly', DOMPointReadOnly);
    global('DOMPoint', DOMPoint);
    global('DOMMatrixReadOnly', DOMMatrixReadOnly);
    global('DOMMatrix', DOMMatrix);
    if (missing('WebKitCSSMatrix')) global('WebKitCSSMatrix', DOMMatrix);
  }

  // ------------------------------------------------------------ events
  const eventClass = (name, Base, fields) => {
    if (!missing(name) || !Base) return;
    const C = class extends Base {
      constructor(type, init = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to construct '${name}': 1 argument required, but only 0 present.`);
        super(type, init);
        for (const [k, d] of fields) Object.defineProperty(this, k, { value: init && init[k] !== undefined ? init[k] : d, enumerable: true });
      }
    };
    Object.defineProperty(C, 'name', { value: name });
    global(name, C);
  };
  // https://drafts.csswg.org/css-animations/#interface-animationevent
  eventClass('AnimationEvent', G.Event, [['animationName', ''], ['elapsedTime', 0], ['pseudoElement', '']]);
  eventClass('TransitionEvent', G.Event, [['propertyName', ''], ['elapsedTime', 0], ['pseudoElement', '']]);
  // https://w3c.github.io/pointerevents/#pointerevent-interface (mouse only)
  eventClass('PointerEvent', G.MouseEvent, [['pointerId', 0], ['width', 1], ['height', 1], ['pressure', 0],
    ['tangentialPressure', 0], ['tiltX', 0], ['tiltY', 0], ['twist', 0], ['altitudeAngle', Math.PI / 2],
    ['azimuthAngle', 0], ['pointerType', ''], ['isPrimary', false]]);
  if (G.PointerEvent && !G.PointerEvent.prototype.getCoalescedEvents) {
    method(G.PointerEvent.prototype, 'getCoalescedEvents', function getCoalescedEvents() { return []; });
    method(G.PointerEvent.prototype, 'getPredictedEvents', function getPredictedEvents() { return []; });
  }
  eventClass('DragEvent', G.MouseEvent, [['dataTransfer', null]]);
  eventClass('StorageEvent', G.Event, [['key', null], ['oldValue', null], ['newValue', null], ['url', ''], ['storageArea', null]]);
  eventClass('MediaQueryListEvent', G.Event, [['media', ''], ['matches', false]]);
  eventClass('SecurityPolicyViolationEvent', G.Event, [['documentURI', ''], ['blockedURI', ''], ['violatedDirective', ''], ['effectiveDirective', ''], ['originalPolicy', ''], ['disposition', 'enforce']]);
  eventClass('ClipboardEvent', G.Event, [['clipboardData', null]]);

  // ------------------------------------------------------------ Blob, File, FileReader
  // https://w3c.github.io/FileAPI/ (in-memory blobs).
  const blobBytes = new WeakMap();
  if (missing('Blob')) {
    const toBytes = (part) => {
      if (part instanceof Blob) return blobBytes.get(part);
      if (part instanceof ArrayBuffer) return new Uint8Array(part.slice(0));
      if (ArrayBuffer.isView(part)) return new Uint8Array(part.buffer.slice(part.byteOffset, part.byteOffset + part.byteLength));
      return new TextEncoder().encode(String(part));
    };
    const normType = (t) => {
      const s = t === undefined ? '' : String(t);
      return /^[\x20-\x7e]*$/.test(s) ? s.toLowerCase() : '';
    };
    class Blob {
      constructor(parts = [], options = {}) {
        if (parts === null || typeof parts !== 'object' || typeof parts[Symbol.iterator] !== 'function') {
          if (arguments.length > 0 && parts !== undefined) throw new TypeError("Failed to construct 'Blob': The provided value cannot be converted to a sequence.");
          parts = [];
        }
        const chunks = Array.from(parts, toBytes);
        const out = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
        let o = 0;
        for (const c of chunks) { out.set(c, o); o += c.length; }
        blobBytes.set(this, out);
        Object.defineProperty(this, '_type', { value: normType(options && options.type), writable: true });
      }
      get size() { return blobBytes.get(this).length; }
      get type() { return this._type; }
      slice(start = 0, end, type) {
        const b = blobBytes.get(this);
        const n = b.length;
        const rel = (v, d) => (v === undefined ? d : v < 0 ? Math.max(n + v, 0) : Math.min(v, n));
        const s = rel(Math.trunc(start) || 0, 0);
        const e = rel(end === undefined ? undefined : Math.trunc(end) || 0, n);
        const r = new Blob([b.subarray(s, Math.max(s, e))]);
        r._type = normType(type);
        return r;
      }
      text() { return Promise.resolve(new TextDecoder().decode(blobBytes.get(this))); }
      arrayBuffer() { return Promise.resolve(blobBytes.get(this).slice().buffer); }
      bytes() { return Promise.resolve(blobBytes.get(this).slice()); }
      stream() {
        if (!G.ReadableStream) throw new TypeError('ReadableStream is not supported.');
        const bytes = blobBytes.get(this).slice();
        return new G.ReadableStream({ start(c) { if (bytes.length) c.enqueue(bytes); c.close(); } });
      }
      get [Symbol.toStringTag]() { return 'Blob'; }
    }
    class File extends Blob {
      constructor(bits, name, options = {}) {
        if (arguments.length < 2) throw new TypeError("Failed to construct 'File': 2 arguments required.");
        super(bits, options);
        Object.defineProperty(this, '_name', { value: String(name) });
        Object.defineProperty(this, '_lastModified', { value: options && options.lastModified !== undefined ? Number(options.lastModified) : Date.now() });
      }
      get name() { return this._name; }
      get lastModified() { return this._lastModified; }
      get webkitRelativePath() { return ''; }
      get [Symbol.toStringTag]() { return 'File'; }
    }
    const b64 = (bytes) => {
      let s = '';
      for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
      return btoa(s);
    };
    class FileReader extends EventTarget {
      constructor() {
        super();
        this._state = 0; this._result = null; this._error = null; this._token = 0;
        for (const h of ['onloadstart', 'onprogress', 'onload', 'onabort', 'onerror', 'onloadend']) this[h] = null;
      }
      get readyState() { return this._state; }
      get result() { return this._result; }
      get error() { return this._error; }
      _read(blob, kind, enc) {
        if (!(blob instanceof Blob)) throw new TypeError("Failed to execute 'read' on 'FileReader': parameter 1 is not of type 'Blob'.");
        if (this._state === 1) throw new DOMException('The object is already busy reading Blobs.', 'InvalidStateError');
        this._state = 1; this._result = null; this._error = null;
        const token = ++this._token;
        const bytes = blobBytes.get(blob);
        const fire = (t) => {
          const e = G.ProgressEvent ? new G.ProgressEvent(t, { lengthComputable: true, loaded: bytes.length, total: bytes.length }) : new Event(t);
          this.dispatchEvent(e);
          const h = this['on' + t];
          if (typeof h === 'function') h.call(this, e);
        };
        setTimeout(() => {
          if (token !== this._token) return;
          fire('loadstart');
          if (kind === 'text') this._result = new TextDecoder(enc || 'utf-8').decode(bytes);
          else if (kind === 'buffer') this._result = bytes.slice().buffer;
          else if (kind === 'binary') { let s = ''; for (const c of bytes) s += String.fromCharCode(c); this._result = s; }
          else this._result = `data:${blob.type || 'application/octet-stream'};base64,${b64(bytes)}`;
          this._state = 2;
          fire('progress'); fire('load'); fire('loadend');
        }, 0);
      }
      readAsText(b, enc) { this._read(b, 'text', enc); }
      readAsArrayBuffer(b) { this._read(b, 'buffer'); }
      readAsBinaryString(b) { this._read(b, 'binary'); }
      readAsDataURL(b) { this._read(b, 'url'); }
      abort() {
        if (this._state !== 1) return;
        this._token++; this._state = 2; this._result = null;
        const e = new Event('abort');
        this.dispatchEvent(e);
        if (typeof this.onabort === 'function') this.onabort.call(this, e);
      }
    }
    for (const [k, v] of [['EMPTY', 0], ['LOADING', 1], ['DONE', 2]]) {
      Object.defineProperty(FileReader, k, { value: v, enumerable: true });
      Object.defineProperty(FileReader.prototype, k, { value: v, enumerable: true });
    }
    global('Blob', Blob);
    global('File', File);
    global('FileReader', FileReader);
    // Object URLs: blobs become `data:` URLs (no blob: URL store yet). They
    // are registered (N.objectUrl) until revoked: a worker started from one
    // has its creator's origin, as from a blob: URL, while other data:
    // workers get an opaque origin.
    if (G.URL) {
      const revoke = URL.revokeObjectURL;
      Object.defineProperty(URL, 'createObjectURL', {
        value: function createObjectURL(obj) {
          if (!(obj instanceof Blob)) throw new TypeError("Failed to execute 'createObjectURL' on 'URL': Overload resolution failed.");
          const url = `data:${obj.type || 'application/octet-stream'};base64,${b64(blobBytes.get(obj))}`;
          N.objectUrl(url, true);
          return url;
        },
        writable: true, configurable: true,
      });
      Object.defineProperty(URL, 'revokeObjectURL', {
        value: function revokeObjectURL(url) {
          N.objectUrl(String(url), false);
          if (typeof revoke === 'function') return revoke.call(this, url);
          return undefined;
        },
        writable: true, configurable: true,
      });
    }
    // fetch()/XMLHttpRequest bodies and Response.blob().
    const prevBody = G.__rustomiumFormDataBody;
    if (typeof prevBody === 'function') {
      Object.defineProperty(G, '__rustomiumFormDataBody', {
        value: function (body) {
          if (body instanceof Blob) return [body.type || 'application/octet-stream', blobBytes.get(body).slice().buffer];
          return prevBody(body);
        },
        writable: true, configurable: true, enumerable: false,
      });
    }
    for (const C of [G.Response, G.Request]) {
      if (C && !('blob' in C.prototype)) {
        method(C.prototype, 'blob', function blob() {
          const type = (this.headers && this.headers.get('content-type')) || '';
          return this.arrayBuffer().then((b) => new Blob([b], { type }));
        });
      }
    }
  }

  // ------------------------------------------------------------ MessageChannel, BroadcastChannel
  // https://html.spec.whatwg.org/multipage/web-messaging.html (same realm).
  const handlerProp = (P, name) => {
    const slot = new WeakMap();
    getter(P, 'on' + name, function () { return slot.get(this) || null; }, function (v) {
      const old = slot.get(this);
      if (old) this.removeEventListener(name, old);
      if (typeof v === 'function') { slot.set(this, v); this.addEventListener(name, v); if (name === 'message' && this.start) this.start(); } else slot.delete(this);
    });
  };
  if (missing('MessageChannel') && G.MessageEvent) {
    const clone = (v) => (G.structuredClone ? G.structuredClone(v) : v);
    class MessagePort extends EventTarget {
      constructor(token) {
        if (token !== illegal) illegal();
        super();
        this._other = null; this._queue = []; this._started = false; this._closed = false;
      }
      postMessage(message) {
        const other = this._other;
        if (!other || this._closed) return;
        other._queue.push(clone(message));
        other._flush();
      }
      _flush() {
        if (!this._started || this._scheduled) return;
        this._scheduled = true;
        setTimeout(() => {
          this._scheduled = false;
          while (this._queue.length && !this._closed) this.dispatchEvent(new MessageEvent('message', { data: this._queue.shift() }));
        }, 0);
      }
      start() { this._started = true; this._flush(); }
      close() { this._closed = true; if (this._other) this._other._other = null; this._other = null; }
    }
    handlerProp(MessagePort.prototype, 'message');
    handlerProp(MessagePort.prototype, 'messageerror');
    class MessageChannel {
      constructor() {
        const a = new MessagePort(illegal);
        const b = new MessagePort(illegal);
        a._other = b; b._other = a;
        Object.defineProperty(this, 'port1', { value: a, enumerable: true });
        Object.defineProperty(this, 'port2', { value: b, enumerable: true });
      }
    }
    global('MessagePort', MessagePort);
    global('MessageChannel', MessageChannel);
  }
  if (missing('BroadcastChannel')) {
    const channels = new Map();
    class BroadcastChannel extends EventTarget {
      constructor(name) {
        if (arguments.length < 1) throw new TypeError("Failed to construct 'BroadcastChannel': 1 argument required, but only 0 present.");
        super();
        this._name = String(name); this._closed = false;
        if (!channels.has(this._name)) channels.set(this._name, new Set());
        channels.get(this._name).add(this);
      }
      get name() { return this._name; }
      postMessage(message) {
        if (this._closed) throw new DOMException('BroadcastChannel is closed.', 'InvalidStateError');
        const data = G.structuredClone ? G.structuredClone(message) : message;
        for (const c of channels.get(this._name) || []) {
          if (c !== this) setTimeout(() => { if (!c._closed) c.dispatchEvent(new MessageEvent('message', { data })); }, 0);
        }
      }
      close() { this._closed = true; const s = channels.get(this._name); if (s) s.delete(this); }
    }
    handlerProp(BroadcastChannel.prototype, 'message');
    handlerProp(BroadcastChannel.prototype, 'messageerror');
    global('BroadcastChannel', BroadcastChannel);
  }

  // ------------------------------------------------------------ animation event handlers
  // https://html.spec.whatwg.org/multipage/webappapis.html#globaleventhandlers
  // (onanimation*, ontransition*) and the legacy prefixed handlers, which
  // listen for the `webkitAnimationEnd`-style event types.
  {
    const types = [['animationstart'], ['animationend'], ['animationiteration'], ['animationcancel'],
      ['transitionrun'], ['transitionstart'], ['transitionend'], ['transitioncancel'],
      ['webkitanimationstart', 'webkitAnimationStart'], ['webkitanimationend', 'webkitAnimationEnd'],
      ['webkitanimationiteration', 'webkitAnimationIteration'], ['webkittransitionend', 'webkitTransitionEnd']];
    for (const P of [G.HTMLElement && HTMLElement.prototype, G.SVGElement && SVGElement.prototype,
      G.Document && Document.prototype, G.Window && Window.prototype]) {
      if (!P) continue;
      for (const [h, type = h] of types) {
        if (Object.prototype.hasOwnProperty.call(P, 'on' + h)) continue;
        const slot = new WeakMap();
        getter(P, 'on' + h, function () { const s = slot.get(this); return s ? s.handler : null; }, function (v) {
          const old = slot.get(this);
          if (old) this.removeEventListener(type, old.listener);
          if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
            const target = this;
            const listener = function (e) {
              const f = slot.get(target);
              if (f && typeof f.handler === 'function') return f.handler.call(target, e);
              return undefined;
            };
            slot.set(this, { handler: v, listener });
            this.addEventListener(type, listener);
          } else {
            slot.delete(this);
          }
        });
      }
    }
  }

  // ------------------------------------------------------------ navigator
  if (G.Navigator) {
    const NP = Navigator.prototype;
    // Gecko-only; Chromium/WebKit do not expose it.
    delete NP.oscpu;
    getter(NP, 'webdriver', function () { return false; });
    getter(NP, 'deviceMemory', function () { return 8; });
    // https://html.spec.whatwg.org/multipage/system-state.html#custom-handlers
    // The arguments are validated as in the specification; the browser has
    // no handler registry, so a valid registration is a no-op (as when the
    // user declines it). [SecureContext]: removed from insecure contexts
    // once the document URL is known (`apply_secure_context`).
    {
      const SAFELISTED = new Set(['bitcoin', 'cabal', 'dat', 'did', 'doi', 'dweb', 'ethereum', 'ftp', 'geo', 'im',
        'ipfs', 'ipns', 'irc', 'ircs', 'magnet', 'mailto', 'matrix', 'mms', 'news', 'nntp', 'openpgp4fpr', 'sftp',
        'sip', 'sms', 'smsto', 'ssb', 'ssh', 'tel', 'urn', 'webcal', 'wtai', 'xmpp']);
      const normalizeHandler = (op, args) => {
        if (args.length < 2) throw new TypeError(`Failed to execute '${op}' on 'Navigator': 2 arguments required, but only ${args.length} present.`);
        const scheme = String(args[0]).replace(/[A-Z]+/g, (c) => c.toLowerCase());
        const url = String(args[1]);
        if (!SAFELISTED.has(scheme) && !/^web\+[a-z]+$/.test(scheme)) {
          throw new DOMException(`Failed to execute '${op}' on 'Navigator': The scheme '${scheme}' doesn't belong to the scheme allowlist. Please prefix non-allowlisted schemes with the string 'web+'.`, 'SecurityError');
        }
        if (!url.includes('%s')) {
          throw new DOMException(`Failed to execute '${op}' on 'Navigator': The url provided ('${url}') does not contain '%s'.`, 'SyntaxError');
        }
        let record;
        try {
          record = new URL(url, document.baseURI);
        } catch (e) {
          throw new DOMException(`Failed to execute '${op}' on 'Navigator': The custom handler URL '${url}' is invalid.`, 'SyntaxError');
        }
        if ((record.protocol !== 'https:' && record.protocol !== 'http:') || record.origin !== G.origin) {
          throw new DOMException(`Failed to execute '${op}' on 'Navigator': Can only register custom handler in the document's origin.`, 'SecurityError');
        }
      };
      method(NP, 'registerProtocolHandler', function registerProtocolHandler(scheme, url) {
        normalizeHandler('registerProtocolHandler', arguments);
      });
      method(NP, 'unregisterProtocolHandler', function unregisterProtocolHandler(scheme, url) {
        normalizeHandler('unregisterProtocolHandler', arguments);
      });
    }
    // https://w3c.github.io/beacon/
    method(NP, 'sendBeacon', function sendBeacon(url, data) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'sendBeacon' on 'Navigator': 1 argument required, but only 0 present.");
      try {
        const init = { method: 'POST', keepalive: true, credentials: 'include', mode: 'no-cors' };
        if (data !== undefined && data !== null) init.body = data;
        G.fetch(String(url), init).catch(() => {});
        return true;
      } catch (e) {
        return false;
      }
    });
    // https://wicg.github.io/ua-client-hints/#navigatoruadata — the values
    // come from the user-agent string (`rustomium_base::client_hints`), as
    // the `Sec-CH-UA*` request headers do. [SecureContext]: whether the
    // context is secure is only known after the preludes ran, so the
    // getter answers `undefined` in insecure contexts.
    const hints = N.uaData();
    if (hints && !('userAgentData' in NP)) {
      const h = JSON.parse(hints);
      const freezeList = (l) => Object.freeze(l.map((b) => ({ brand: b.brand, version: b.version })));
      let token = false;
      class NavigatorUAData {
        constructor() { if (!token) illegal(); }
        get brands() { return brandList; }
        get mobile() { return false; }
        get platform() { return h.platform; }
        getHighEntropyValues(wanted) {
          try {
            if (arguments.length < 1) throw new TypeError("Failed to execute 'getHighEntropyValues' on 'NavigatorUAData': 1 argument required, but only 0 present.");
            if (wanted === null || typeof wanted !== 'object' || typeof wanted[Symbol.iterator] !== 'function') {
              throw new TypeError("Failed to execute 'getHighEntropyValues' on 'NavigatorUAData': The provided value cannot be converted to a sequence.");
            }
            const asked = new Set(Array.from(wanted, String));
            const all = {
              architecture: h.architecture, bitness: h.bitness, formFactors: h.formFactors,
              fullVersionList: h.fullVersionList, model: '', platformVersion: h.platformVersion,
              uaFullVersion: h.uaFullVersion, wow64: false,
            };
            // A dictionary: members in lexicographic order (WebIDL).
            const out = {};
            for (const k of ['architecture', 'bitness', 'brands', 'formFactors', 'fullVersionList', 'mobile',
              'model', 'platform', 'platformVersion', 'uaFullVersion', 'wow64']) {
              if (k === 'brands') out.brands = h.brands.map((b) => ({ brand: b.brand, version: b.version }));
              else if (k === 'mobile') out.mobile = false;
              else if (k === 'platform') out.platform = h.platform;
              else if (asked.has(k)) {
                const v = all[k];
                out[k] = Array.isArray(v) ? v.map((x) => (typeof x === 'object' ? { brand: x.brand, version: x.version } : x)) : v;
              }
            }
            return Promise.resolve(out);
          } catch (e) {
            return Promise.reject(e);
          }
        }
        toJSON() {
          return { brands: h.brands.map((b) => ({ brand: b.brand, version: b.version })), mobile: false, platform: h.platform };
        }
      }
      Object.defineProperty(NavigatorUAData.prototype, Symbol.toStringTag, { value: 'NavigatorUAData', configurable: true });
      const brandList = freezeList(h.brands);
      token = true;
      const uaData = new NavigatorUAData();
      token = false;
      global('NavigatorUAData', NavigatorUAData);
      getter(NP, 'userAgentData', function userAgentData() { return G.isSecureContext === false ? undefined : uaData; });
    }
    // https://wicg.github.io/netinfo/ — the values Chrome reports on a
    // desktop with a good connection (it rounds them and caps `downlink`
    // at 10 Mbit/s so they cannot identify a network).
    if (G.EventTarget && !('connection' in NP)) {
      let token = false;
      class NetworkInformation extends EventTarget {
        constructor() { if (!token) illegal(); super(); }
        get effectiveType() { return '4g'; }
        get rtt() { return 50; }
        get downlink() { return 10; }
        get saveData() { return false; }
      }
      let onchange = null;
      def(NetworkInformation.prototype, 'onchange', {
        get() { return onchange; },
        set(v) { onchange = typeof v === 'function' || (typeof v === 'object' && v !== null) ? v : null; },
      });
      Object.defineProperty(NetworkInformation.prototype, Symbol.toStringTag, { value: 'NetworkInformation', configurable: true });
      token = true;
      const connection = new NetworkInformation();
      token = false;
      global('NetworkInformation', NetworkInformation);
      getter(NP, 'connection', function connection_() { return connection; });
    }
    if (!('permissions' in NP)) {
      class PermissionStatus extends EventTarget {
        constructor(name, state) { super(); this._name = name; this._state = state; this.onchange = null; }
        get name() { return this._name; }
        get state() { return this._state; }
      }
      class Permissions {
        query(desc) {
          if (!desc || typeof desc !== 'object' || !('name' in desc)) return Promise.reject(new TypeError("Failed to execute 'query' on 'Permissions': required member name is undefined."));
          return Promise.resolve(new PermissionStatus(String(desc.name), 'prompt'));
        }
      }
      global('PermissionStatus', PermissionStatus);
      global('Permissions', Permissions);
      const perms = new Permissions();
      getter(NP, 'permissions', function () { return perms; });
    }
  }

  // ------------------------------------------------------------ performance
  // Navigation Timing (Level 1 `performance.timing`/`navigation` and the
  // Level 2 entry) and User Timing marks/measures.
  if (G.Performance && G.performance) {
    const PP = Performance.prototype;
    const origin = () => performance.timeOrigin;
    const stamps = { domInteractive: 0, domContentLoadedEventStart: 0, domContentLoadedEventEnd: 0, domComplete: 0, loadEventStart: 0, loadEventEnd: 0 };
    const now = () => performance.now();
    // (The prelude runs before the document exists: DOMContentLoaded
    // bubbles to the window.)
    G.addEventListener('DOMContentLoaded', () => {
      if (!stamps.domInteractive) stamps.domInteractive = now();
      stamps.domContentLoadedEventStart = now();
      setTimeout(() => { stamps.domContentLoadedEventEnd = now(); }, 0);
    });
    G.addEventListener('load', () => {
      if (!stamps.domComplete) stamps.domComplete = now();
      stamps.loadEventStart = now();
      setTimeout(() => { stamps.loadEventEnd = now(); }, 0);
    });
    class PerformanceEntry {
      constructor(token, name, entryType, startTime, duration) {
        if (token !== illegal) illegal();
        this._n = name; this._t = entryType; this._s = startTime; this._d = duration;
      }
      get name() { return this._n; }
      get entryType() { return this._t; }
      get startTime() { return this._s; }
      get duration() { return this._d; }
      toJSON() { return { name: this.name, entryType: this.entryType, startTime: this.startTime, duration: this.duration }; }
    }
    class PerformanceMark extends PerformanceEntry {
      constructor(name, options = {}) {
        if (typeof name !== 'string' && arguments.length < 1) throw new TypeError("Failed to construct 'PerformanceMark': 1 argument required.");
        super(illegal, String(name), 'mark', options && options.startTime !== undefined ? Number(options.startTime) : now(), 0);
        this._detail = options && options.detail !== undefined ? options.detail : null;
      }
      get detail() { return this._detail; }
    }
    class PerformanceMeasure extends PerformanceEntry {
      get detail() { return this._detail === undefined ? null : this._detail; }
    }
    const navProps = ['unloadEventStart', 'unloadEventEnd', 'redirectStart', 'redirectEnd', 'workerStart', 'fetchStart', 'domainLookupStart',
      'domainLookupEnd', 'connectStart', 'secureConnectionStart', 'connectEnd', 'requestStart', 'responseStart', 'responseEnd',
      'domInteractive', 'domContentLoadedEventStart', 'domContentLoadedEventEnd', 'domComplete', 'loadEventStart', 'loadEventEnd'];
    const relative = (k) => (k in stamps ? stamps[k] : (k.startsWith('unload') || k.startsWith('redirect') || k === 'workerStart' || k === 'secureConnectionStart' ? 0 : 0));
    class PerformanceResourceTiming extends PerformanceEntry {}
    class PerformanceNavigationTiming extends PerformanceResourceTiming {
      get type() { return 'navigate'; }
      get redirectCount() { return 0; }
      get initiatorType() { return 'navigation'; }
      get nextHopProtocol() { return ''; }
      get transferSize() { return 0; }
      get encodedBodySize() { return 0; }
      get decodedBodySize() { return 0; }
      get serverTiming() { return []; }
      get duration() { return stamps.loadEventEnd; }
      toJSON() {
        const o = super.toJSON();
        for (const k of navProps) o[k] = this[k];
        o.type = this.type;
        o.redirectCount = 0;
        return o;
      }
    }
    for (const k of navProps) getter(PerformanceNavigationTiming.prototype, k, function () { return relative(k); });
    const navEntry = new PerformanceNavigationTiming(illegal, G.location ? G.location.href : '', 'navigation', 0, 0);
    // https://w3c.github.io/navigation-timing/#the-performancetiming-interface (epoch ms)
    class PerformanceTiming {
      constructor(token) { if (token !== illegal) illegal(); }
      get navigationStart() { return Math.round(origin()); }
      toJSON() { const o = {}; for (const k of ['navigationStart'].concat(navProps)) o[k] = this[k]; return o; }
    }
    for (const k of navProps) {
      getter(PerformanceTiming.prototype, k, function () {
        const r = relative(k);
        if (k in stamps && !r) return 0;
        if (k.startsWith('unload') || k.startsWith('redirect') || k === 'workerStart' || k === 'secureConnectionStart') return 0;
        return Math.round(origin() + r);
      });
    }
    class PerformanceNavigation {
      constructor(token) { if (token !== illegal) illegal(); }
      get type() { return 0; }
      get redirectCount() { return 0; }
      toJSON() { return { type: 0, redirectCount: 0 }; }
    }
    for (const [k, v] of [['TYPE_NAVIGATE', 0], ['TYPE_RELOAD', 1], ['TYPE_BACK_FORWARD', 2], ['TYPE_RESERVED', 255]]) {
      Object.defineProperty(PerformanceNavigation, k, { value: v, enumerable: true });
      Object.defineProperty(PerformanceNavigation.prototype, k, { value: v, enumerable: true });
    }
    const timing = new PerformanceTiming(illegal);
    const navigation = new PerformanceNavigation(illegal);
    getter(PP, 'timing', function () { return timing; });
    getter(PP, 'navigation', function () { return navigation; });
    const entries = [];
    const all = () => [navEntry].concat(entries);
    method(PP, 'getEntries', function getEntries() { return all().sort((a, b) => a.startTime - b.startTime); });
    method(PP, 'getEntriesByType', function getEntriesByType(type) { return all().filter((e) => e.entryType === String(type)); });
    method(PP, 'getEntriesByName', function getEntriesByName(name, type) {
      return all().filter((e) => e.name === String(name) && (type === undefined || e.entryType === String(type)));
    });
    method(PP, 'mark', function mark(name, options) {
      const m = new PerformanceMark(name, options);
      entries.push(m);
      N.stepMark(m.name);
      return m;
    });
    const markTime = (v) => {
      if (v === undefined) return undefined;
      if (typeof v === 'number') return v;
      const name = String(v);
      for (let i = entries.length - 1; i >= 0; i--) if (entries[i].entryType === 'mark' && entries[i].name === name) return entries[i].startTime;
      if (name === 'navigationStart') return 0;
      if (navProps.includes(name)) return relative(name);
      throw new DOMException(`The mark '${name}' does not exist.`, 'SyntaxError');
    };
    method(PP, 'measure', function measure(name, start, end) {
      let s; let e; let detail = null;
      if (start && typeof start === 'object') {
        s = markTime(start.start); e = markTime(start.end);
        if (start.duration !== undefined) {
          if (s === undefined && e !== undefined) s = e - start.duration;
          else e = (s || 0) + Number(start.duration);
        }
        detail = start.detail === undefined ? null : start.detail;
      } else {
        s = markTime(start); e = markTime(end);
      }
      if (s === undefined) s = 0;
      if (e === undefined) e = now();
      const m = new PerformanceMeasure(illegal, String(name), 'measure', s, e - s);
      m._detail = detail;
      entries.push(m);
      return m;
    });
    const clear = (type) => function (name) {
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i].entryType === type && (name === undefined || entries[i].name === String(name))) entries.splice(i, 1);
      }
    };
    method(PP, 'clearMarks', clear('mark'));
    method(PP, 'clearMeasures', clear('measure'));
    for (const [n, c] of [['PerformanceEntry', PerformanceEntry], ['PerformanceMark', PerformanceMark], ['PerformanceMeasure', PerformanceMeasure],
      ['PerformanceResourceTiming', PerformanceResourceTiming], ['PerformanceNavigationTiming', PerformanceNavigationTiming],
      ['PerformanceTiming', PerformanceTiming], ['PerformanceNavigation', PerformanceNavigation]]) {
      if (missing(n)) global(n, c);
    }
  }

  // ------------------------------------------------------------ visualViewport
  // https://drafts.csswg.org/cssom-view/#the-visualviewport-interface (no pinch zoom)
  if (missing('visualViewport')) {
    class VisualViewport extends EventTarget {
      constructor(token) { if (token !== illegal) illegal(); super(); }
      get offsetLeft() { return 0; }
      get offsetTop() { return 0; }
      get pageLeft() { return G.scrollX; }
      get pageTop() { return G.scrollY; }
      get width() { return G.document && G.document.documentElement ? G.document.documentElement.clientWidth || G.innerWidth : G.innerWidth; }
      get height() { return G.innerHeight; }
      get scale() { return 1; }
    }
    handlerProp(VisualViewport.prototype, 'resize');
    handlerProp(VisualViewport.prototype, 'scroll');
    const vv = new VisualViewport(illegal);
    G.addEventListener('resize', () => vv.dispatchEvent(new Event('resize')));
    G.addEventListener('scroll', () => vv.dispatchEvent(new Event('scroll')), { passive: true });
    global('VisualViewport', VisualViewport);
    global('visualViewport', vv);
  }

  // ------------------------------------------------------------ Element.checkVisibility()
  // https://drafts.csswg.org/cssom-view/#dom-element-checkvisibility
  if (G.Element && !('checkVisibility' in Element.prototype)) {
    method(Element.prototype, 'checkVisibility', function checkVisibility(options = {}) {
      if (!this.isConnected) return false;
      for (let el = this; el && el.nodeType === 1; el = el.parentElement || (el.parentNode && el.parentNode.host) || null) {
        const cs = G.getComputedStyle(el);
        if (cs.display === 'none' || cs.contentVisibility === 'hidden' && el !== this) return false;
        if ((options.opacityProperty || options.checkOpacity) && cs.opacity === '0') return false;
      }
      if (options.visibilityProperty || options.checkVisibilityCSS) {
        if (G.getComputedStyle(this).visibility !== 'visible') return false;
      }
      return true;
    });
  }

  // ------------------------------------------------------------ CSSOM: element sheets
  // https://drafts.csswg.org/cssom/#the-linkstyle-interface — `style.sheet`,
  // `link.sheet` and `document.styleSheets`. Rules inserted with
  // insertRule() (CSS-in-JS libraries such as emotion and styled-components
  // in production mode) reach the style system through N.setCssom; the
  // sheet resets when the element's text changes, as specified.
  if (typeof G.CSSStyleSheet === 'function' && typeof G.CSSRule === 'function' && G.HTMLStyleElement) {
    // The top-level rules of a style sheet's text, split the way CSS Syntax
    // tokenizes it: strings, escapes, comments, url() and the (), [] and {}
    // blocks, so a `}` inside parentheses or a string does not end a rule.
    // A rule left open at the end of the text gets the closers that the end
    // of the input implies (https://drafts.csswg.org/css-syntax/#consume-simple-block),
    // so it stays self-contained when the rules are joined again: one
    // insertRule()d `.a{width:calc(1px}` must not swallow the rules after it,
    // as each rule is parsed on its own. A selector without a block at the
    // end is no rule and is dropped, unless `whole` asks for every part (to
    // tell insertRule() text with anything after its rule). (Kept in step
    // with the copy in prelude.js, for constructed sheets.)
    // Unknown at-rules (misspelt names), invalid `@custom-media` and
    // invalid `@property` rules are dropped by the parser: they are not in
    // the CSSOM, and insertRule() rejects them. (`@charset` is never in
    // the CSSOM.)
    // `@position-try <dashed-ident> { … }` (CSS Anchor Positioning 1 §5.1).
    const POSITION_TRY_RULE = /^@position-try\s+--(?:[-\w]|[^\0-\x7f]|\\[^\n\r\f])+\s*\{/i;
    const KNOWN_AT_RULES = new Set(['import', 'namespace', 'media', 'supports', 'font-face', 'keyframes', 'page',
      'layer', 'container', 'property', 'counter-style', 'font-feature-values', 'font-palette-values', 'scope',
      'starting-style', 'view-transition', 'position-try', 'custom-media', 'function', 'navigation', 'location',
      'route']);
    // `@custom-media <extension-name> [<media-query-list> | true | false];`
    const customMediaValid = (r) => {
      const m = /^@custom-media\s+(--[-\w]*)(\s[^]*)$/i.exec(r.replace(/\/\*[^]*?\*\//g, ' ').replace(/;\s*$/, ''));
      if (!m) return false;
      const rest = m[2].trim();
      if (/^(true|false)$/i.test(rest)) return true;
      return rest !== '' && !/[!;{}]/.test(rest) && !/(^|\s)(true|false)(\s|$)/i.test(rest);
    };
    // `@font-feature-values <family-name># { <declaration-rule-list> }`
    // (CSS Fonts 4, 6.9): the family names and the feature value blocks as
    // [type, Map(name -> values)] in order of first appearance (blocks of
    // one type merge; a later definition of a name replaces the value but
    // keeps the position), or null when the rule is invalid. Invalid value
    // definitions and unknown blocks are dropped.
    const FFV_LIMITS = { stylistic: [1, 1], 'historical-forms': [1, 1], styleset: [1, Infinity],
      'character-variant': [1, 2], swash: [1, 1], ornaments: [1, 1], annotation: [1, 1] };
    const FFV_NOT_FAMILY = new Set(['serif', 'sans-serif', 'cursive', 'fantasy', 'monospace', 'system-ui', 'emoji',
      'math', 'fangsong', 'ui-serif', 'ui-sans-serif', 'ui-monospace', 'ui-rounded']);
    const CSS_WIDE = new Set(['inherit', 'initial', 'unset', 'revert', 'revert-layer', 'default']);
    // CSS Syntax tokens (just what the rule needs), nested into blocks.
    const cssComponents = (s) => {
      const n = s.length;
      let i = 0;
      const toks = [];
      const isStart = (c) => c !== undefined && /[a-zA-Z_\u0080-￿]/.test(c);
      const isName = (c) => c !== undefined && /[-\w\u0080-￿]/.test(c);
      const validEsc = (k) => s[k] === '\\' && k + 1 < n && !/[\n\r\f]/.test(s[k + 1]);
      const startsIdent = (k) => (s[k] === '-' ? isStart(s[k + 1]) || s[k + 1] === '-' || validEsc(k + 1) : isStart(s[k]) || validEsc(k));
      const escape = () => {
        i++;
        const m = /^[0-9a-fA-F]{1,6}/.exec(s.slice(i, i + 6));
        if (m) {
          i += m[0].length;
          if (s[i] === '\r' && s[i + 1] === '\n') i += 2;
          else if (/[ \t\n\r\f]/.test(s[i] || '')) i++;
          const cp = parseInt(m[0], 16);
          return String.fromCodePoint(cp === 0 || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff) ? 0xfffd : cp);
        }
        if (i >= n) return '�';
        const cp = s.codePointAt(i);
        i += cp > 0xffff ? 2 : 1;
        return String.fromCodePoint(cp);
      };
      const name = () => {
        let v = '';
        for (;;) {
          if (isName(s[i])) v += s[i++];
          else if (validEsc(i)) v += escape();
          else return v;
        }
      };
      while (i < n) {
        const c = s[i];
        if (c === '/' && s[i + 1] === '*') { const e = s.indexOf('*/', i + 2); i = e < 0 ? n : e + 2; continue; }
        if (/[ \t\n\r\f]/.test(c)) { while (i < n && /[ \t\n\r\f]/.test(s[i])) i++; toks.push({ t: ' ' }); continue; }
        if (c === '"' || c === "'") {
          let v = '', bad = false;
          i++;
          while (i < n && s[i] !== c) {
            if (/[\n\r\f]/.test(s[i])) { bad = true; break; }
            if (s[i] === '\\') {
              if (i + 1 >= n) { i++; continue; }
              if (/[\n\r\f]/.test(s[i + 1])) { i += s[i + 1] === '\r' && s[i + 2] === '\n' ? 3 : 2; continue; }
              v += escape();
              continue;
            }
            v += s[i++];
          }
          if (!bad) i++;
          toks.push(bad ? { t: 'bad' } : { t: 'str', v });
          continue;
        }
        const num = /^[+-]?(\d*\.\d+|\d+)([eE][+-]?\d+)?/.exec(s.slice(i, i + 64));
        if (num && !(c === '-' && startsIdent(i))) {
          i += num[0].length;
          if (s[i] === '%') { i++; toks.push({ t: 'other' }); } else if (startsIdent(i)) { name(); toks.push({ t: 'other' }); } else toks.push({ t: 'num', v: num[0] });
          continue;
        }
        if (c === '@' && startsIdent(i + 1)) { i++; toks.push({ t: '@', v: name() }); continue; }
        if (startsIdent(i)) {
          const v = name();
          if (s[i] === '(') { i++; toks.push({ t: '(', v }); } else toks.push({ t: 'ident', v });
          continue;
        }
        if (c === '\\') { i++; toks.push({ t: 'other' }); continue; }
        toks.push({ t: c });
        i++;
      }
      let k = 0;
      const CLOSE = { '{': '}', '(': ')', '[': ']' };
      const level = (end) => {
        const out = [];
        while (k < toks.length) {
          const t = toks[k++];
          if (end && t.t === end) return out;
          if (CLOSE[t.t]) out.push({ t: t.t + CLOSE[t.t], v: level(CLOSE[t.t]) });
          else out.push(t);
        }
        return out;
      };
      return level(null);
    };
    const trimWs = (l) => {
      let a = 0, b = l.length;
      while (a < b && l[a].t === ' ') a++;
      while (b > a && l[b - 1].t === ' ') b--;
      return l.slice(a, b);
    };
    const splitOn = (l, t) => {
      const out = [[]];
      for (const c of l) { if (c.t === t) out.push([]); else out[out.length - 1].push(c); }
      return out;
    };
    const parseFontFeatureValues = (text) => {
      const top = trimWs(cssComponents(text));
      if (!top.length || top[0].t !== '@' || top[0].v.toLowerCase().replace(/^-(webkit|moz|o|ms)-/, '') !== 'font-feature-values') return null;
      const b = top.findIndex((c) => c.t === '{}');
      if (b < 0 || trimWs(top.slice(b + 1)).some((c) => c.t !== ';')) return null;
      const families = [];
      for (const part of splitOn(top.slice(1, b), ',')) {
        const f = trimWs(part);
        if (f.length === 1 && f[0].t === 'str') { families.push({ str: f[0].v }); continue; }
        const words = f.filter((c) => c.t !== ' ');
        if (!words.length || words.some((c) => c.t !== 'ident' || c.v.startsWith('--') || CSS_WIDE.has(c.v.toLowerCase()))) return null;
        if (words.length === 1 && FFV_NOT_FAMILY.has(words[0].v.toLowerCase())) return null;
        families.push({ idents: words.map((c) => c.v) });
      }
      const blocks = new Map();
      const body = top[b].v;
      let k = 0;
      while (k < body.length) {
        const c = body[k];
        if (c.t === ' ' || c.t === ';') { k++; continue; }
        if (c.t !== '@') {
          // A declaration (a descriptor) runs to its `;`; anything else is
          // a (nested) qualified rule, through its block.
          let p = k + 1;
          while (p < body.length && body[p].t === ' ') p++;
          const decl = c.t === 'ident' && p < body.length && body[p].t === ':';
          while (k < body.length && body[k].t !== ';' && (decl || body[k].t !== '{}')) k++;
          k++;
          continue;
        }
        // An at-rule: through its block or its `;`.
        let j = k + 1;
        while (j < body.length && body[j].t !== ';' && body[j].t !== '{}') j++;
        const type = c.v.toLowerCase();
        const limits = FFV_LIMITS[type];
        if (j < body.length && body[j].t === '{}' && limits && trimWs(body.slice(k + 1, j)).length === 0) {
          if (!blocks.has(type)) blocks.set(type, new Map());
          const defs = blocks.get(type);
          for (const d of splitOn(body[j].v, ';')) {
            const decl = trimWs(d);
            if (decl.length < 2 || decl[0].t !== 'ident') continue;
            let p = 1;
            while (p < decl.length && decl[p].t === ' ') p++;
            if (p >= decl.length || decl[p].t !== ':') continue;
            const vals = decl.slice(p + 1).filter((v) => v.t !== ' ');
            if (vals.some((v) => v.t !== 'num' || !/^\+?\d+$/.test(v.v))) continue;
            if (vals.length < limits[0] || vals.length > limits[1]) continue;
            defs.set(decl[0].v, vals.map((v) => String(parseInt(v.v, 10))));
          }
        }
        k = j + 1;
      }
      return { families, blocks };
    };
    // CSSOM "serialize an identifier" and "serialize a string".
    const serializeIdent = (s) => {
      // (Most identifiers need no escapes.)
      if (/^-?[A-Za-z_][-\w]*$/.test(s)) return s;
      let out = '';
      const cps = Array.from(s);
      cps.forEach((ch, idx) => {
        const cp = ch.codePointAt(0);
        if (cp === 0) out += '�';
        else if ((cp >= 1 && cp <= 0x1f) || cp === 0x7f || (idx === 0 && /\d/.test(ch)) || (idx === 1 && /\d/.test(ch) && cps[0] === '-')) out += `\\${cp.toString(16)} `;
        else if (idx === 0 && ch === '-' && cps.length === 1) out += '\\-';
        else if (cp >= 0x80 || /[-_0-9A-Za-z]/.test(ch)) out += ch;
        else out += `\\${ch}`;
      });
      return out;
    };
    const serializeString = (s) => '"' + Array.from(s).map((ch) => {
      const cp = ch.codePointAt(0);
      if (cp === 0) return '�';
      if ((cp >= 1 && cp <= 0x1f) || cp === 0x7f) return `\\${cp.toString(16)} `;
      return ch === '"' || ch === '\\' ? `\\${ch}` : ch;
    }).join('') + '"';
    // `@namespace <prefix>? [<string> | <url>];`
    const NAMESPACE_RULE = /^@namespace\s+(?:((?:[-\w\u0080-￿]|\\[^\n])+)\s*)?(url\(\s*(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^)"'\s]*)\s*\)|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')\s*;?$/i;
    const knownAtRule = (r) => {
      if (r[0] !== '@') return true;
      const m = /^@([-\w]+)/.exec(r);
      if (!m) return false;
      const name = m[1].toLowerCase().replace(/^-(webkit|moz|o|ms)-/, '');
      if (!KNOWN_AT_RULES.has(name)) return false;
      if (name === 'custom-media') return customMediaValid(r);
      if (name === 'namespace') return NAMESPACE_RULE.test(r);
      if (name === 'import') return /^@import\s*(url\(|["'])/i.test(r);
      if (name === 'font-feature-values') return parseFontFeatureValues(r) !== null;
      if (name === 'page') return pageSelectorsValid(r.slice(m[0].length, blockStart(r)));
      if (name === 'position-try') return POSITION_TRY_RULE.test(r);
      return name !== 'property' || N.cssPropertyRule(r) !== null;
    };
    // `<page-selector-list>?` (css-page §3): each selector a page name
    // and/or page pseudo-classes, without whitespace inside.
    // A page name: an ident token (escapes included; \x5c is `\`).
    const PAGE_NAME_ESCAPE = /\x5c(?:[0-9a-fA-F]{1,6}[ \t\n\r\f]?|[^\n\r\f0-9a-fA-F])/.source;
    const PAGE_NAME = String.raw`-?(?:[a-zA-Z_]|[^\0-\x7f]|${PAGE_NAME_ESCAPE})(?:[-\w]|[^\0-\x7f]|${PAGE_NAME_ESCAPE})*`;
    const PAGE_SELECTOR = new RegExp(`^(${PAGE_NAME})?(:(first|left|right|blank))*$`, 'i');
    const pageSelectorsValid = (text) => {
      const t = String(text).trim();
      return t === '' || t.split(',').every((s) => {
        const sel = s.trim();
        return sel !== '' && PAGE_SELECTOR.test(sel);
      });
    };
    // The end of a qualified rule's prelude (its `{`), past strings,
    // comments and () and [] blocks; -1 for none.
    const blockStart = (t) => {
      let depth = 0;
      for (let i = 0; i < t.length; i++) {
        const c = t[i];
        if (c === '{' && depth === 0) return i;
        if (c === '(' || c === '[') depth++;
        else if ((c === ')' || c === ']') && depth > 0) depth--;
        else if (c === '\\') i++;
        else if (c === '"' || c === "'") {
          i++;
          while (i < t.length && t[i] !== c) i += t[i] === '\\' ? 2 : 1;
        } else if (c === '/' && t[i + 1] === '*') {
          const e = t.indexOf('*/', i + 2);
          if (e < 0) return -1;
          i = e + 1;
        }
      }
      return -1;
    };
    // A style rule with its selector list validated and serialized by the
    // style engine's parser (`N.cssSelector`, cached by text): null when
    // the selector list is invalid, as the parser drops the rule (and
    // insertRule() throws for it). `ns` is the text of the sheet's
    // `@namespace` rules (for prefixed selectors); `nested` marks a rule
    // nested in a style rule (relative selectors).
    const styleRule = (r, ns = '', nested = false) => {
      const b = blockStart(r);
      if (b < 0) return null;
      const sel = N.cssSelector(r.slice(0, b), nested ? 1 : 0, ns);
      return sel === null ? null : `${sel} ${r.slice(b)}`;
    };
    // The rules of `parts` the parser keeps (known and valid at-rules,
    // style rules with valid selectors, serialized).
    const keepRules = (parts, nested = false, ns = '') => {
      const out = [];
      for (const r of parts) {
        if (!r.length) continue;
        if (r[0] === '@') {
          if (!knownAtRule(r)) continue;
          if (/^@namespace\b/i.test(r)) ns += r;
          out.push(r);
          continue;
        }
        const t = styleRule(r, ns, nested);
        if (t !== null) out.push(t);
      }
      return out;
    };
    // The text of the `@namespace` rules among `rules`.
    const namespaceText = (rules) => {
      let ns = '';
      for (const r of rules) {
        if (/^@namespace\b/i.test(r)) ns += r;
        else if (!/^@(import|charset|layer)\b/i.test(r)) break;
      }
      return ns;
    };
    // One rule for insertRule() (CSSOM "parse a CSS rule"): its text,
    // validated and serialized, or a SyntaxError.
    const parseOneRule = (text, nested = false, ns = '') => {
      const parts = splitRules(String(text), true);
      const kept = parts.length === 1 ? keepRules(parts, nested, ns) : [];
      if (kept.length !== 1) throw new DOMException(`Failed to parse the rule '${text}'.`, 'SyntaxError');
      return kept[0];
    };
    // The top-level rules of `text`; with `whole`, every part unfiltered.
    const splitRules = (text, whole = false, nested = false) => {
      const out = [];
      const stack = [];
      const n = text.length;
      let start = 0, i = 0, tail = '';
      const pending = (end) => text.slice(start, end).trim();
      while (i < n) {
        const c = text[i];
        if (c === '/' && text[i + 1] === '*') {
          const e = text.indexOf('*/', i + 2);
          if (e < 0) { tail = '*/'; break; }
          if (stack.length === 0 && pending(i) === '') start = e + 2;
          i = e + 2;
          continue;
        }
        if (c === '\\') { i += /[\n\r\f]/.test(text[i + 1] || '') ? 1 : 2; continue; }
        if (c === '"' || c === "'") {
          let j = i + 1;
          while (j < n && text[j] !== c && !/[\n\r\f]/.test(text[j])) j += text[j] === '\\' ? 2 : 1;
          if (j >= n) { tail = c; break; }
          // (A newline ends a bad string before it.)
          i = text[j] === c ? j + 1 : j;
          continue;
        }
        if ((c === 'u' || c === 'U') && /^url\(/i.test(text.slice(i, i + 4)) && !/[-\w\u0080-\uffff\\]/.test(text[i - 1] || '')) {
          let j = i + 4;
          while (j < n && /[ \t\n\r\f]/.test(text[j])) j++;
          if (text[j] !== '"' && text[j] !== "'") {
            // An unquoted url token (or a bad url): through the next `)`.
            while (j < n && text[j] !== ')') j += text[j] === '\\' ? 2 : 1;
            if (j >= n) { tail = ')'; break; }
            i = j + 1;
            continue;
          }
        }
        if ((c === '<' || c === '-') && (text.startsWith('<!--', i) || text.startsWith('-->', i)) && stack.length === 0 && pending(i) === '') {
          // CDO and CDC tokens are ignored at the top level.
          i += c === '<' ? 4 : 3;
          start = i;
          continue;
        }
        if (c === '{') stack.push('}');
        else if (c === '(') stack.push(')');
        else if (c === '[') stack.push(']');
        else if (c === '}' || c === ')' || c === ']') {
          // (A closer that ends no open block is an ordinary token.)
          if (stack[stack.length - 1] === c) {
            stack.pop();
            if (c === '}' && stack.length === 0) { out.push(pending(i + 1)); start = i + 1; }
          }
        } else if (c === ';' && stack.length === 0 && pending(i).startsWith('@')) {
          out.push(pending(i + 1));
          start = i + 1;
        }
        i++;
      }
      let rest = text.slice(start).trim();
      if (rest !== '' || tail !== '') {
        const at = rest.startsWith('@');
        if (at || stack[0] === '}') {
          rest = (text.slice(start) + tail + stack.reverse().join('')).trim();
          if (at && !rest.endsWith('}') && !rest.endsWith(';')) rest += ';';
          out.push(rest);
        } else if (whole && out.length) {
          out.push(rest);
        }
      }
      return whole ? out : keepRules(out, nested);
    };
    const BaseRule = G.CSSRule;
    const KINDS = { import: 3, media: 4, 'font-face': 5, page: 6, keyframes: 7, namespace: 10, supports: 12 };
    const ruleKind = (t) => {
      const m = /^@([-a-zA-Z]+)/.exec(t);
      if (!m) return 1;
      const n = m[1].toLowerCase().replace(/^-(webkit|moz|o)-/, '');
      return KINDS[n] || 0;
    };
    const inner = (t) => {
      const a = blockStart(t);
      const b = t.lastIndexOf('}');
      return a < 0 || b < a ? '' : t.slice(a + 1, b);
    };
    let makeRule = null;
    // Rule lists are built once per (immutable) grouping rule, and once per
    // sheet change: scripts index `sheet.cssRules[i]` in loops, which
    // re-split the sheet's text on every access before.
    const groupLists = new WeakMap();
    // Where a rule object lives ({ sheet } state or { rule } parent), and
    // the texts of rules changed through the CSSOM (a style rule's `style`,
    // and the grouping rules around it): the change is written back into
    // the sheet's rule text and handed to the style system.
    const ruleParents = new WeakMap();
    const ruleTexts = new WeakMap();
    // A rule's source text: what the sheet holds for it (and the style
    // system parses); `cssText` is its serialization.
    const srcText = (r) => {
      const t = ruleTexts.get(r);
      return t !== undefined ? t : Reflect.get(BaseRule.prototype, 'cssText', r);
    };
    // A CSSRuleList: an array (kept in place as rules change) whose
    // prototype adds `item()`.
    class CSSRuleList extends Array {
      static get [Symbol.species]() { return Array; }
      item(i) { return this[i >>> 0] || null; }
    }
    Object.defineProperty(CSSRuleList.prototype, Symbol.toStringTag, { value: 'CSSRuleList', configurable: true });
    const ruleList = (l) => Object.setPrototypeOf(l, CSSRuleList.prototype);
    const ruleIn = (s) => (t) => { const r = makeRule(t); ruleParents.set(r, { sheet: s }); return r; };
    const ruleChanged = (rule, text) => {
      ruleTexts.set(rule, text);
      const p = ruleParents.get(rule);
      if (!p) return;
      if (p.rule) {
        regroup(p.rule);
        return;
      }
      const s = p.sheet;
      const i = s.list ? s.list.indexOf(rule) : -1;
      if (i < 0) return;
      s.rules[i] = text;
      if (!isLink(s)) commit(s);
    };
    // A grouping rule's text again from its prelude and child rules.
    const regroup = (rule) => {
      const t = srcText(rule);
      const kids = groupLists.get(rule) || [];
      // (`@page` keeps its declarations before its margin rules.)
      const decls = rule instanceof CSSPageRule ? rule.style.cssText : '';
      ruleChanged(rule, `${t.slice(0, blockStart(t)).trim()} { ${[decls, ...kids.map(srcText)].filter((x) => x).join(' ')} }`);
    };
    // Whether `r` is inside a style rule (CSS Nesting).
    const inStyleRule = (r) => {
      for (let p = ruleParents.get(r); p && p.rule; p = ruleParents.get(p.rule)) {
        if (p.rule instanceof CSSStyleRule) return true;
      }
      return false;
    };
    getter(BaseRule.prototype, 'parentRule', function () {
      const p = ruleParents.get(this);
      return (p && p.rule) || null;
    });
    getter(BaseRule.prototype, 'parentStyleSheet', function () {
      let p = ruleParents.get(this);
      while (p && p.rule) p = ruleParents.get(p.rule);
      return (p && p.sheet && p.sheet.sheet) || null;
    });
    // The CSS-required order of a sheet's rules (CSSOM "insert a CSS
    // rule"): `@import`s, then `@namespace`s, then the rest (`@charset` and
    // `@layer` statements anywhere before them).
    const orderOf = (r) => {
      if (r.charCodeAt(0) !== 64) return 3;
      if (/^@import\b/i.test(r)) return 1;
      if (/^@namespace\b/i.test(r)) return 2;
      if (/^@layer\b[^{]*;$/i.test(r)) return 0;
      return 3;
    };
    const checkOrder = (rules, index, rule) => {
      const k = orderOf(rule);
      if (k === 0) return;
      if (k === 3) {
        // (The sheet's rules are in order: only the next one can be an
        // `@import` or `@namespace` that must stay before it. CSS-in-JS
        // inserts thousands of rules: no scan.)
        const o = index < rules.length ? orderOf(rules[index]) : 3;
        if (o === 1 || o === 2) throw new DOMException('Failed to insert the rule.', 'HierarchyRequestError');
        return;
      }
      for (let i = 0; i < rules.length; i++) {
        const o = orderOf(rules[i]);
        if (o !== 0 && (i < index ? o > k : o < k)) {
          throw new DOMException('Failed to insert the rule.', 'HierarchyRequestError');
        }
      }
      if (k === 2 && rules.some((r) => orderOf(r) === 3)) {
        throw new DOMException('Failed to insert the rule.', 'InvalidStateError');
      }
    };
    class CSSGroupingRule extends BaseRule {
      get type() { return 0; }
      get cssText() { return srcText(this); }
      get cssRules() {
        let l = groupLists.get(this);
        if (!l) {
          // (`@import` and `@namespace` are not allowed in a group.)
          l = ruleList(splitRules(inner(srcText(this)), false, this instanceof CSSStyleRule || inStyleRule(this))
            .filter((r) => !/^@(import|namespace)/i.test(r)).map(makeRule));
          for (const r of l) ruleParents.set(r, { rule: this });
          groupLists.set(this, l);
        }
        return l;
      }
      insertRule(rule, index = 0) {
        if (arguments.length === 0) throw new TypeError("Failed to execute 'insertRule' on 'CSSGroupingRule': 1 argument required.");
        const l = this.cssRules;
        index = index >>> 0;
        if (index > l.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
        const text = parseOneRule(rule, this instanceof CSSStyleRule || inStyleRule(this));
        if (/^@(import|namespace)\b/i.test(text)) throw new DOMException('Failed to insert the rule.', 'HierarchyRequestError');
        const r = makeRule(text);
        ruleParents.set(r, { rule: this });
        l.splice(index, 0, r);
        regroup(this);
        return index;
      }
      deleteRule(index) {
        if (arguments.length === 0) throw new TypeError("Failed to execute 'deleteRule' on 'CSSGroupingRule': 1 argument required.");
        const l = this.cssRules;
        index = index >>> 0;
        if (index >= l.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
        ruleParents.delete(l[index]);
        l.splice(index, 1);
        regroup(this);
      }
    }
    // A grouping rule's serialization: its prelude, then its rules one per
    // line (CSSOM "serialize a CSS rule").
    const groupText = (head, rule) => {
      const kids = rule.cssRules;
      return `${head} {` + kids.map((k) => '\n  ' + k.cssText).join('') + '\n}';
    };
    // A declaration block's methods that change it.
    const STYLE_MUTATORS = new Set(['setProperty', 'removeProperty']);
    const ruleStyles = new WeakMap();
    class CSSStyleRule extends BaseRule {
      get type() { return 1; }
      // `selector { declarations }`, serialized (a rule with nested rules,
      // which the declaration block does not hold, keeps its text).
      get cssText() {
        const t = srcText(this);
        if (inner(t).includes('{')) return t;
        const decls = this.style.cssText;
        return `${this.selectorText} { ${decls}${decls ? ' ' : ''}}`;
      }
      get selectorText() {
        const t = srcText(this);
        const i = blockStart(t);
        return (i < 0 ? t : t.slice(0, i)).trim();
      }
      // A valid selector list replaces the rule's (an invalid one is
      // ignored).
      set selectorText(v) {
        const p = ruleParents.get(this);
        let ns = '';
        for (let q = p; q; q = q.rule ? ruleParents.get(q.rule) : null) {
          if (q.sheet) ns = namespaceText(q.sheet.rules);
        }
        const sel = N.cssSelector(String(v), inStyleRule(this) ? 1 : 0, ns);
        if (sel === null) return;
        const t = srcText(this);
        ruleChanged(this, `${sel} ${t.slice(blockStart(t))}`);
      }
      // The rule's declarations, live: a change through them changes the
      // rule (and the sheet's style).
      get style() {
        let p = ruleStyles.get(this);
        if (p) return p;
        const d = G.document.createElement('div');
        fillDecls(d, blockParts(inner(srcText(this))).decls);
        const decl = d.style;
        const sync = () => {
          const body = (d.getAttribute('style') || '').trim();
          ruleChanged(this, `${this.selectorText} { ${body}${body ? ' ' : ''}}`);
        };
        p = new Proxy(decl, {
          get: (o, k) => {
            const v = Reflect.get(o, k, o);
            if (typeof v !== 'function' || k === 'constructor') return v;
            if (STYLE_MUTATORS.has(k)) return (...a) => { const r = v.apply(o, a); sync(); return r; };
            return v.bind(o);
          },
          set: (o, k, v) => {
            // (Declarations are parsed as a rule's: invalid ones go.)
            if (k === 'cssText') fillDecls(d, blockParts(String(v)).decls);
            else Reflect.set(o, k, v, o);
            sync();
            return true;
          },
        });
        ruleStyles.set(this, p);
        return p;
      }
      set style(v) { this.style.cssText = v; }
    }
    // MediaList (https://drafts.csswg.org/cssom/#the-medialist-interface):
    // a view of a media query list held as text by its owner (a rule's
    // prelude, an element's `media` attribute, a constructed sheet's
    // option), normalized by the style engine's media query parser
    // (`N.cssMediaList`).
    const mediaLists = new WeakMap();
    const mlState = (o) => {
      const m = mediaLists.get(o);
      if (!m) throw new TypeError('Illegal invocation');
      return m;
    };
    const mlItems = (m) => {
      const t = m.get();
      if (m.text !== t) {
        m.text = t;
        m.items = N.cssMediaList(t);
      }
      return m.items;
    };
    const isIndex = (k) => typeof k === 'string' && /^(0|[1-9]\d*)$/.test(k);
    class MediaList {
      constructor() { illegal(); }
      get mediaText() { return mlItems(mlState(this)).join(', '); }
      set mediaText(v) {
        const m = mlState(this);
        m.set(N.cssMediaList(v === null ? '' : String(v)).join(', '));
      }
      get length() { return mlItems(mlState(this)).length; }
      item(index) {
        const l = mlItems(mlState(this));
        index = index >>> 0;
        return index < l.length ? l[index] : null;
      }
      appendMedium(medium) {
        const m = mlState(this);
        if (arguments.length === 0) throw new TypeError("Failed to execute 'appendMedium' on 'MediaList': 1 argument required.");
        const q = N.cssMediaList(String(medium));
        if (q.length !== 1) return;
        const l = mlItems(m);
        if (l.includes(q[0])) return;
        m.set([...l, q[0]].join(', '));
      }
      deleteMedium(medium) {
        const m = mlState(this);
        if (arguments.length === 0) throw new TypeError("Failed to execute 'deleteMedium' on 'MediaList': 1 argument required.");
        const q = N.cssMediaList(String(medium));
        const l = mlItems(m);
        const rest = q.length === 1 ? l.filter((x) => x !== q[0]) : l;
        if (rest.length === l.length) throw new DOMException('Failed to delete the medium.', 'NotFoundError');
        m.set(rest.join(', '));
      }
      toString() { return this.mediaText; }
      [Symbol.iterator]() { return mlItems(mlState(this))[Symbol.iterator](); }
    }
    Object.defineProperty(MediaList.prototype, Symbol.toStringTag, { value: 'MediaList', configurable: true });
    const mlHandler = {
      get(t, k, recv) {
        if (isIndex(k)) return mlItems(mlState(recv))[+k];
        return Reflect.get(t, k, recv);
      },
      has(t, k) { return isIndex(k) ? +k < mlItems(mlState(mlProxy.get(t))).length : Reflect.has(t, k); },
      ownKeys(t) {
        return [...mlItems(mlState(mlProxy.get(t))).map((_, i) => String(i)), ...Reflect.ownKeys(t)];
      },
      getOwnPropertyDescriptor(t, k) {
        if (isIndex(k)) {
          const l = mlItems(mlState(mlProxy.get(t)));
          return +k < l.length ? { value: l[+k], writable: false, enumerable: true, configurable: true } : undefined;
        }
        return Reflect.getOwnPropertyDescriptor(t, k);
      },
      set(t, k, v, recv) { return isIndex(k) ? true : Reflect.set(t, k, v, recv); },
      defineProperty(t, k, d) { return isIndex(k) ? false : Reflect.defineProperty(t, k, d); },
    };
    // `matchMedia(q).media`: the query list serialized the same way.
    if (G.MediaQueryList) {
      const rawMedia = Object.getOwnPropertyDescriptor(G.MediaQueryList.prototype, 'media');
      if (rawMedia && rawMedia.get) {
        getter(G.MediaQueryList.prototype, 'media', function () {
          return N.cssMediaList(rawMedia.get.call(this)).join(', ');
        });
      }
    }
    const mlProxy = new WeakMap();
    // The MediaList of `owner` (one per owner: [SameObject]).
    const mediaListOwners = new WeakMap();
    const mediaListFor = (owner, get, set) => {
      let p = mediaListOwners.get(owner);
      if (p) return p;
      const t = Object.create(MediaList.prototype);
      p = new Proxy(t, mlHandler);
      mlProxy.set(t, p);
      mediaLists.set(p, { get, set, text: null, items: [] });
      mediaListOwners.set(owner, p);
      return p;
    };
    class CSSConditionRule extends CSSGroupingRule {
      get conditionText() {
        const t = srcText(this);
        const m = /^@[-\w]+/.exec(t);
        return t.slice(m ? m[0].length : 0, blockStart(t)).trim().replace(/\s+/g, ' ');
      }
    }
    class CSSMediaRule extends CSSConditionRule {
      get type() { return 4; }
      get conditionText() { return this.media.mediaText; }
      get media() {
        return mediaListFor(this, () => {
          const t = srcText(this);
          return t.slice(6, blockStart(t));
        }, (text) => {
          const t = srcText(this);
          ruleChanged(this, `@media ${text} ${t.slice(blockStart(t))}`);
        });
      }
      set media(v) { this.media.mediaText = v; }
      get cssText() {
        const m = this.media.mediaText;
        return groupText(`@media ${m}`, this);
      }
    }
    class CSSSupportsRule extends CSSConditionRule {
      get type() { return 12; }
      get cssText() { return groupText(`@supports ${this.conditionText}`, this); }
    }
    // `@import url [layer] [supports()] [media]`: the media part.
    const importParts = (t) => {
      const m = /^@import\s*(url\((?:[^)"']|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')*\)|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')\s*((?:layer(?:\([^)]*\))?\s*)?(?:supports\((?:[^()]|\([^()]*\))*\)\s*)?)/i.exec(t);
      if (!m) return { head: t.replace(/;\s*$/, ''), media: '' };
      return { head: m[0].trim(), media: t.slice(m[0].length).replace(/;\s*$/, '').trim() };
    };
    // `@namespace`: prefix and URI.
    const namespaceParts = (t) => {
      const m = NAMESPACE_RULE.exec(t) || [];
      let uri = m[2] || '';
      const u = /^url\(\s*(.*?)\s*\)$/is.exec(uri);
      if (u) uri = u[1];
      if (/^["']/.test(uri)) uri = uri.slice(1, -1).replace(/\\(.)/g, '$1');
      return { prefix: m[1] || '', uri };
    };
    class CSSNamespaceRule extends BaseRule {
      get type() { return 10; }
      get namespaceURI() { return namespaceParts(srcText(this)).uri; }
      get prefix() { return namespaceParts(srcText(this)).prefix; }
      get cssText() {
        const { prefix, uri } = namespaceParts(srcText(this));
        return `@namespace ${prefix ? prefix + ' ' : ''}url(${serializeString(uri)});`;
      }
    }
    // A page selector list (checked by `pageSelectorsValid`), serialized
    // (`a, b:left`), or null if invalid.
    const PAGE_PSEUDO = /:(first|left|right|blank)/gi;
    const pageSelector = (text) => {
      const t = String(text).replace(/\/\*[^]*?\*\//g, ' ').trim();
      if (!pageSelectorsValid(t)) return null;
      if (t === '') return '';
      return t.split(',').map((p) => p.trim().replace(PAGE_PSEUDO, (m) => m.toLowerCase())).join(', ');
    };
    // A block's contents split into declarations and nested rules (the
    // margin rules of `@page`), comments removed from declarations.
    const blockParts = (text) => {
      const decls = [], rules = [];
      let depth = 0, start = 0, q = null;
      const n = text.length;
      for (let i = 0; i <= n; i++) {
        const c = text[i];
        if (q) {
          if (c === '\\') i++;
          else if (c === q) q = null;
          continue;
        }
        if (c === '"' || c === "'") { q = c; continue; }
        if (c === '/' && text[i + 1] === '*') {
          const e = text.indexOf('*/', i + 2);
          i = e < 0 ? n - 1 : e + 1;
          continue;
        }
        if (c === '(' || c === '[' || c === '{') { depth++; continue; }
        if (c === ')' || c === ']') { depth--; continue; }
        if (c === '}') {
          depth--;
          const part = text.slice(start, i + 1).replace(/^(\s|\/\*[^]*?\*\/)*/, '');
          // (A nested rule: an at-rule or a qualified rule with a block. A
          // property name followed by `:` and then a space or the block is a
          // declaration whose value has a `{}`-block, as `color:{var(--x)}`;
          // a selector's pseudo-class follows its `:` directly.)
          if (depth <= 0 && (part[0] === '@' || !/^(--|-?[A-Za-z_][\w-]*\s*:[\s{])/.test(part))) {
            rules.push(part.trim());
            start = i + 1;
            depth = 0;
          }
          continue;
        }
        if (i === n || (c === ';' && depth <= 0)) {
          const part = text.slice(start, i).replace(/\/\*[^]*?\*\//g, ' ').trim();
          start = i + 1;
          if (part) (part[0] === '@' ? rules : decls).push(part);
        }
      }
      return { decls, rules };
    };
    // The page descriptors the style system has no properties for: their
    // values serialized, or null when invalid (CSS-wide keywords are not
    // valid for descriptors).
    const PAGE_SIZES = new Set(['a5', 'a4', 'a3', 'b5', 'b4', 'jis-b5', 'jis-b4', 'letter', 'legal', 'ledger']);
    const PAGE_LENGTH = /^(?:0|\+?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?(?:px|cm|mm|q|in|pt|pc|em|rem|ex|rex|ch|rch|cap|rcap|ic|ric|lh|rlh|vw|vh|vi|vb|vmin|vmax|svw|svh|lvw|lvh|dvw|dvh))$/i;
    const PAGE_DESCRIPTORS = new Set(['size', 'page-orientation']);
    const pageDescriptor = (name, value) => {
      const v = String(value).trim();
      if (v === '') return null;
      const words = v.split(/\s+/);
      const lower = words.map((w) => w.toLowerCase());
      if (name === 'page-orientation') {
        return words.length === 1 && /^(upright|rotate-left|rotate-right)$/.test(lower[0]) ? lower[0] : null;
      }
      // `size: <length [0,∞]>{1,2} | auto | [ <page-size> || [ portrait | landscape ] ]`
      if (words.length > 2) return null;
      if (words.length === 1 && lower[0] === 'auto') return 'auto';
      if (words.every((w) => PAGE_LENGTH.test(w))) return words.join(' ');
      let size = null, orient = null;
      for (const w of lower) {
        if (size === null && PAGE_SIZES.has(w)) size = w;
        else if (orient === null && (w === 'portrait' || w === 'landscape')) orient = w;
        else return null;
      }
      // (`portrait` is the default orientation of a named size.)
      return [size, size !== null && orient === 'portrait' ? null : orient].filter((x) => x !== null).join(' ');
    };
    const IMPORTANT = /!\s*important\s*$/i;
    // Fills the inline block of `d` from declaration texts as a rule's
    // block is parsed: invalid declarations (an unknown property, a value
    // the property does not take) are dropped, as setProperty() does.
    const fillDecls = (d, list) => {
      d.setAttribute('style', '');
      const s = d.style;
      for (const t of list) {
        const c = t.indexOf(':');
        if (c <= 0) continue;
        let v = t.slice(c + 1);
        const important = IMPORTANT.test(v);
        if (important) v = v.replace(IMPORTANT, '');
        v = v.trim();
        if (v !== '') s.setProperty(t.slice(0, c).trim(), v, important ? 'important' : '');
      }
    };
    // A live declaration block for a page-context rule (`@page` and its
    // margin rules): properties through an element's declarations,
    // `@page`'s descriptors kept here; `write` gets its new text.
    const pageStyles = new WeakMap();
    const pageStyleFor = (rule, decls, write, descriptors) => {
      let p = pageStyles.get(rule);
      if (p) return p;
      const d = G.document.createElement('div');
      const decl = d.style;
      const extra = new Map();
      const load = (list) => {
        extra.clear();
        const plain = [];
        for (const t of list) {
          const c = t.indexOf(':');
          const name = c < 0 ? '' : t.slice(0, c).trim().toLowerCase();
          if (descriptors && PAGE_DESCRIPTORS.has(name)) {
            let v = t.slice(c + 1);
            const important = IMPORTANT.test(v);
            if (important) v = v.replace(IMPORTANT, '');
            const value = pageDescriptor(name, v);
            if (value !== null) {
              extra.delete(name);
              extra.set(name, { value, important });
            }
          } else {
            plain.push(t);
          }
        }
        fillDecls(d, plain);
      };
      load(decls);
      const text = () => {
        const a = decl.cssText;
        const b = [...extra].map(([k, e]) => `${k}: ${e.value}${e.important ? ' !important' : ''};`).join(' ');
        return a && b ? `${a} ${b}` : a || b;
      };
      const sync = () => write(text());
      const own = (n) => descriptors && PAGE_DESCRIPTORS.has(n);
      const methods = {
        getPropertyValue: (n) => {
          n = String(n).toLowerCase();
          return own(n) ? (extra.has(n) ? extra.get(n).value : '') : decl.getPropertyValue(n);
        },
        getPropertyPriority: (n) => {
          n = String(n).toLowerCase();
          return own(n) ? (extra.has(n) && extra.get(n).important ? 'important' : '') : decl.getPropertyPriority(n);
        },
        setProperty: (n, v, prio = '') => {
          n = String(n).toLowerCase();
          if (own(n)) {
            if (v === null || String(v) === '') {
              extra.delete(n);
            } else {
              const value = pageDescriptor(n, v);
              if (value === null) return;
              extra.set(n, { value, important: String(prio).toLowerCase() === 'important' });
            }
          } else {
            decl.setProperty(n, v, prio);
          }
          sync();
        },
        removeProperty: (n) => {
          n = String(n).toLowerCase();
          let old;
          if (own(n)) {
            old = extra.has(n) ? extra.get(n).value : '';
            extra.delete(n);
          } else {
            old = decl.removeProperty(n);
          }
          sync();
          return old;
        },
        item: (i) => {
          i >>>= 0;
          return i < decl.length ? decl.item(i) : [...extra.keys()][i - decl.length] || '';
        },
      };
      p = new Proxy(decl, {
        get: (o, k) => {
          if (k === 'cssText') return text();
          if (k === 'length') return o.length + extra.size;
          if (Object.prototype.hasOwnProperty.call(methods, k)) return methods[k];
          if (isIndex(k)) return methods.item(Number(k)) || undefined;
          const v = Reflect.get(o, k, o);
          return typeof v === 'function' && k !== 'constructor' ? v.bind(o) : v;
        },
        set: (o, k, v) => {
          if (k === 'cssText') load(blockParts(String(v)).decls);
          else Reflect.set(o, k, v, o);
          sync();
          return true;
        },
      });
      pageStyles.set(rule, p);
      return p;
    };
    // The margin rules of `@page` (CSS Paged Media §5.2).
    const MARGIN_RULE = /^@(top-left-corner|top-left|top-center|top-right|top-right-corner|bottom-left-corner|bottom-left|bottom-center|bottom-right|bottom-right-corner|left-top|left-middle|left-bottom|right-top|right-middle|right-bottom)\s*\{/i;
    const pageTexts = new WeakMap();
    // A page rule's parts: its declarations and its margin rules.
    const pageParts = (r) => {
      const t = srcText(r);
      let c = pageTexts.get(r);
      if (!c || c.t !== t) {
        const parts = blockParts(inner(t));
        c = { t, decls: parts.decls, rules: parts.rules.filter((x) => MARGIN_RULE.test(x)) };
        pageTexts.set(r, c);
      }
      return c;
    };
    class CSSMarginRule extends BaseRule {
      get type() { return 9; }
      get name() { return MARGIN_RULE.exec(srcText(this))[1].toLowerCase(); }
      get style() {
        return pageStyleFor(this, blockParts(inner(srcText(this))).decls, (body) => {
          ruleChanged(this, `@${this.name} { ${body}${body ? ' ' : ''}}`);
        }, false);
      }
      set style(v) { this.style.cssText = v; }
      get cssText() {
        const b = this.style.cssText;
        return `@${this.name} { ${b}${b ? ' ' : ''}}`;
      }
    }
    class CSSPageRule extends CSSGroupingRule {
      get type() { return 6; }
      get selectorText() {
        const t = srcText(this);
        return pageSelector(t.slice(5, blockStart(t))) || '';
      }
      set selectorText(v) {
        const sel = pageSelector(v);
        if (sel === null) return;
        const t = srcText(this);
        ruleChanged(this, `@page ${sel}${sel ? ' ' : ''}${t.slice(blockStart(t))}`);
      }
      get cssRules() {
        let l = groupLists.get(this);
        if (!l) {
          l = ruleList(pageParts(this).rules.map((t) => new CSSMarginRule(t)));
          for (const r of l) ruleParents.set(r, { rule: this });
          groupLists.set(this, l);
        }
        return l;
      }
      get style() {
        return pageStyleFor(this, pageParts(this).decls, (body) => {
          const t = srcText(this);
          const kids = (groupLists.get(this) || []).map(srcText).join(' ');
          ruleChanged(this, `${t.slice(0, blockStart(t)).trim()} { ${[body, kids].filter((x) => x).join(' ')} }`);
        }, true);
      }
      set style(v) { this.style.cssText = v; }
      // Only margin rules go inside `@page`.
      insertRule(rule, index = 0) {
        if (arguments.length === 0) throw new TypeError("Failed to execute 'insertRule' on 'CSSGroupingRule': 1 argument required.");
        const l = this.cssRules;
        index = index >>> 0;
        if (index > l.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
        const parts = blockParts(String(rule));
        const text = parts.decls.length === 0 && parts.rules.length === 1 ? parts.rules[0] : '';
        if (!MARGIN_RULE.test(text) || !text.endsWith('}')) throw new DOMException(`Failed to parse the rule '${rule}'.`, 'SyntaxError');
        const r = new CSSMarginRule(text);
        ruleParents.set(r, { rule: this });
        l.splice(index, 0, r);
        regroup(this);
        return index;
      }
      get cssText() {
        const sel = this.selectorText;
        const b = [this.style.cssText, ...this.cssRules.map((r) => r.cssText)].filter((x) => x).join(' ');
        return `@page ${sel}${sel ? ' ' : ''}{ ${b}${b ? ' ' : ''}}`;
      }
    }
    class CSSImportRule extends BaseRule {
      get type() { return 3; }
      get media() {
        return mediaListFor(this, () => importParts(srcText(this)).media, (text) => {
          ruleChanged(this, `${importParts(srcText(this)).head}${text ? ' ' + text : ''};`);
        });
      }
      set media(v) { this.media.mediaText = v; }
    }
    class CSSFontFaceRule extends BaseRule { get type() { return 5; } }
    // `@position-try`: its declarations of the properties it accepts.
    const POSITION_TRY_PROPS = new Set(['top', 'right', 'bottom', 'left', 'inset', 'inset-block', 'inset-inline',
      'inset-block-start', 'inset-block-end', 'inset-inline-start', 'inset-inline-end', 'margin', 'margin-top',
      'margin-right', 'margin-bottom', 'margin-left', 'margin-block', 'margin-inline', 'margin-block-start',
      'margin-block-end', 'margin-inline-start', 'margin-inline-end', 'width', 'height', 'min-width', 'min-height',
      'max-width', 'max-height', 'block-size', 'inline-size', 'min-block-size', 'min-inline-size', 'max-block-size',
      'max-inline-size', 'align-self', 'justify-self', 'place-self', 'position-anchor', 'position-area']);
    const tryName = (n) => {
      n = String(n);
      return (n.includes('-') ? n : n.replace(/[A-Z]/g, (c) => '-' + c.toLowerCase())).toLowerCase();
    };
    const tryDecls = (list) => list.filter((t) => {
      const c = t.indexOf(':');
      return c > 0 && POSITION_TRY_PROPS.has(t.slice(0, c).trim().toLowerCase()) && !IMPORTANT.test(t);
    });
    const tryStyles = new WeakMap();
    // (Not the global: reading it defines the ~600 attributes of
    // CSSStyleDeclaration, see prelude.js.)
    const StyleDeclaration = G.__rustomiumStyleDeclaration || G.CSSStyleDeclaration || Object;
    delete G.__rustomiumStyleDeclaration;
    class CSSPositionTryDescriptors extends StyleDeclaration {}
    const tryStyleFor = (rule, decls, write) => {
      let p = tryStyles.get(rule);
      if (p) return p;
      const d = G.document.createElement('div');
      const decl = d.style;
      fillDecls(d, tryDecls(decls));
      const sync = () => write(decl.cssText);
      const methods = {
        setProperty: (n, v, prio = '') => {
          n = String(n).toLowerCase();
          if (!POSITION_TRY_PROPS.has(n) || String(prio).toLowerCase() === 'important') return;
          decl.setProperty(n, v);
          sync();
        },
        removeProperty: (n) => {
          const old = decl.removeProperty(n);
          sync();
          return old;
        },
      };
      p = new Proxy(decl, {
        get: (o, k) => {
          if (Object.prototype.hasOwnProperty.call(methods, k)) return methods[k];
          const v = Reflect.get(o, k, o);
          // (Only the accepted properties are attributes.)
          if (typeof v === 'string' && typeof k === 'string' && k !== 'cssText' && !POSITION_TRY_PROPS.has(tryName(k))) return undefined;
          return typeof v === 'function' && k !== 'constructor' ? v.bind(o) : v;
        },
        set: (o, k, v) => {
          if (k === 'cssText') fillDecls(d, tryDecls(blockParts(String(v)).decls));
          else if (typeof k === 'string' && POSITION_TRY_PROPS.has(tryName(k))) Reflect.set(o, k, v, o);
          else return true;
          sync();
          return true;
        },
        getPrototypeOf: () => CSSPositionTryDescriptors.prototype,
      });
      tryStyles.set(rule, p);
      return p;
    };
    class CSSPositionTryRule extends BaseRule {
      get type() { return 0; }
      get name() {
        const t = srcText(this);
        return t.slice(13, blockStart(t)).trim();
      }
      get style() {
        return tryStyleFor(this, blockParts(inner(srcText(this))).decls, (body) => {
          ruleChanged(this, `@position-try ${this.name} { ${body}${body ? ' ' : ''}}`);
        });
      }
      set style(v) { this.style.cssText = v; }
      get cssText() {
        const b = this.style.cssText;
        return `@position-try ${this.name} { ${b}${b ? ' ' : ''}}`;
      }
    }
    class CSSKeyframesRule extends BaseRule {
      get type() { return 7; }
      get name() {
        const t = this.cssText;
        return t.slice(t.indexOf(' ') + 1, t.indexOf('{')).trim();
      }
    }
    // `@property` (CSS Properties and Values API): the descriptors as the
    // style system parsed them (only valid rules get here).
    const propertyRules = new WeakMap();
    const propertyOf = (r) => {
      let p = propertyRules.get(r);
      if (!p) {
        p = N.cssPropertyRule(Reflect.get(BaseRule.prototype, 'cssText', r)) || ['', '', false, null];
        propertyRules.set(r, p);
      }
      return p;
    };
    class CSSPropertyRule extends BaseRule {
      get type() { return 0; }
      get name() { return propertyOf(this)[0]; }
      get syntax() { return propertyOf(this)[1]; }
      get inherits() { return propertyOf(this)[2]; }
      get initialValue() { return propertyOf(this)[3]; }
      get cssText() {
        const [name, syntax, inherits, initial] = propertyOf(this);
        const quoted = JSON.stringify(syntax);
        return `@property ${name} { syntax: ${quoted}; inherits: ${inherits}; ` +
          (initial === null ? '' : `initial-value: ${initial}; `) + '}';
      }
    }
    // `@font-feature-values`: the parsed family names and one
    // CSSFontFeatureValuesMap per feature type, serialized from them (only
    // valid rules get here). Changes through the CSSOM are written back
    // into the sheet.
    const featureMapOwners = new WeakMap();
    // Each map's serialized entries: a new key is appended to it, other
    // changes serialize the map again when the text is next needed (a
    // loop of `set`s is linear, not quadratic).
    const featureMapTexts = new WeakMap();
    const featureMapText = (m) => {
      let t = featureMapTexts.get(m);
      if (t === undefined) {
        t = '';
        for (const [k, v] of Map.prototype.entries.call(m)) t += `${serializeIdent(k)}: ${v.join(' ')}; `;
        featureMapTexts.set(m, t);
      }
      return t;
    };
    class CSSFontFeatureValuesMap extends Map {
      set(key, value) {
        const vals = (Array.isArray(value) ? value : [value]).map((x) => Number(x) >>> 0);
        const k = String(key);
        const t = featureMapTexts.get(this);
        if (t !== undefined && !Map.prototype.has.call(this, k)) {
          featureMapTexts.set(this, `${t}${serializeIdent(k)}: ${vals.join(' ')}; `);
        } else {
          featureMapTexts.delete(this);
        }
        super.set(k, vals);
        const owner = featureMapOwners.get(this);
        if (owner) owner();
        return this;
      }
      delete(key) {
        const r = super.delete(String(key));
        if (r) featureMapTexts.delete(this);
        const owner = featureMapOwners.get(this);
        if (r && owner) owner();
        return r;
      }
      clear() {
        super.clear();
        featureMapTexts.delete(this);
        const owner = featureMapOwners.get(this);
        if (owner) owner();
      }
    }
    const featureValues = new WeakMap();
    const featureValuesOf = (r) => {
      let p = featureValues.get(r);
      if (p) return p;
      const parsed = parseFontFeatureValues(Reflect.get(BaseRule.prototype, 'cssText', r)) || { families: [], blocks: new Map() };
      const blocks = new Map();
      for (const type of [...parsed.blocks.keys(), ...Object.keys(FFV_LIMITS)]) {
        if (blocks.has(type)) continue;
        const m = new CSSFontFeatureValuesMap();
        for (const [k, v] of parsed.blocks.get(type) || []) Map.prototype.set.call(m, k, v.map(Number));
        featureMapOwners.set(m, () => ruleChanged(r, r.cssText));
        blocks.set(type, m);
      }
      p = { families: parsed.families, blocks };
      featureValues.set(r, p);
      return p;
    };
    class CSSFontFeatureValuesRule extends BaseRule {
      get type() { return 14; }
      get fontFamily() {
        return featureValuesOf(this).families
          .map((f) => (f.str !== undefined ? serializeString(f.str) : f.idents.map(serializeIdent).join(' '))).join(', ');
      }
      set fontFamily(v) {
        const parsed = parseFontFeatureValues(`@font-feature-values ${v} {}`);
        if (!parsed) return;
        featureValuesOf(this).families = parsed.families;
        ruleChanged(this, this.cssText);
      }
      get annotation() { return featureValuesOf(this).blocks.get('annotation'); }
      get ornaments() { return featureValuesOf(this).blocks.get('ornaments'); }
      get stylistic() { return featureValuesOf(this).blocks.get('stylistic'); }
      get swash() { return featureValuesOf(this).blocks.get('swash'); }
      get characterVariant() { return featureValuesOf(this).blocks.get('character-variant'); }
      get styleset() { return featureValuesOf(this).blocks.get('styleset'); }
      get historicalForms() { return featureValuesOf(this).blocks.get('historical-forms'); }
      get cssText() {
        let out = `@font-feature-values ${this.fontFamily} { `;
        for (const [type, defs] of featureValuesOf(this).blocks) {
          if (!defs.size) continue;
          out += `@${type} { ${featureMapText(defs)}} `;
        }
        return out + '}';
      }
    }
    makeRule = (t) => {
      if (/^@property\b/i.test(t)) return new CSSPropertyRule(t);
      if (/^@position-try\b/i.test(t)) return new CSSPositionTryRule(t);
      if (/^@(-(webkit|moz|o|ms)-)?font-feature-values\b/i.test(t)) return new CSSFontFeatureValuesRule(t);
      switch (ruleKind(t)) {
        case 1: return new CSSStyleRule(t);
        case 3: return new CSSImportRule(t);
        case 4: return new CSSMediaRule(t);
        case 5: return new CSSFontFaceRule(t);
        case 7: return new CSSKeyframesRule(t);
        case 12: return new CSSSupportsRule(t);
        case 10: return new CSSNamespaceRule(t);
        case 6: return new CSSPageRule(t);
        default: return new CSSGroupingRule(t);
      }
    };
    for (const [n, c] of [['CSSGroupingRule', CSSGroupingRule], ['CSSStyleRule', CSSStyleRule], ['CSSMediaRule', CSSMediaRule],
      ['CSSSupportsRule', CSSSupportsRule], ['CSSImportRule', CSSImportRule], ['CSSFontFaceRule', CSSFontFaceRule],
      ['CSSKeyframesRule', CSSKeyframesRule], ['CSSPropertyRule', CSSPropertyRule],
      ['CSSFontFeatureValuesRule', CSSFontFeatureValuesRule], ['CSSFontFeatureValuesMap', CSSFontFeatureValuesMap],
      ['CSSConditionRule', CSSConditionRule], ['MediaList', MediaList], ['CSSRuleList', CSSRuleList],
      ['CSSNamespaceRule', CSSNamespaceRule], ['CSSPageRule', CSSPageRule], ['CSSMarginRule', CSSMarginRule],
      ['CSSPositionTryRule', CSSPositionTryRule], ['CSSPositionTryDescriptors', CSSPositionTryDescriptors]]) {
      if (missing(n)) global(n, c);
    }
    for (const [k, v] of [['STYLE_RULE', 1], ['CHARSET_RULE', 2], ['IMPORT_RULE', 3], ['MEDIA_RULE', 4], ['FONT_FACE_RULE', 5],
      ['PAGE_RULE', 6], ['KEYFRAMES_RULE', 7], ['KEYFRAME_RULE', 8], ['MARGIN_RULE', 9], ['NAMESPACE_RULE', 10], ['SUPPORTS_RULE', 12],
      ['FONT_FEATURE_VALUES_RULE', 14]]) {
      if (!(k in BaseRule)) Object.defineProperty(BaseRule, k, { value: v, enumerable: true });
      if (!(k in BaseRule.prototype)) Object.defineProperty(BaseRule.prototype, k, { value: v, enumerable: true });
    }
    const owned = new WeakMap(); // sheet -> { sheet, owner, base, rules, disabled }
    // Constructed sheets (prelude.js) keep their state there; their rules
    // are the same rule objects as an element's sheet's.
    const constructed = G.__rustomiumConstructedSheets;
    delete G.__rustomiumConstructedSheets;
    // A `<style>`'s sheet text: its child text content (the text of its
    // Text children, as the style system reads it; not that of other
    // descendants).
    const childText = (el) => {
      let t = '';
      for (let n = el.firstChild; n; n = n.nextSibling) if (n.nodeType === 3) t += n.data;
      return t;
    };
    // Replaces the rule objects of a live list (the old ones are detached).
    const relist = (s) => {
      if (!s.list) return;
      for (const r of s.list) ruleParents.delete(r);
      s.list.splice(0, s.list.length, ...s.rules.map(ruleIn(s)));
    };
    const st = (sheet) => {
      const s = owned.get(sheet);
      if (!s) {
        const c = constructed ? constructed.state(sheet) : null;
        if (!c) throw new TypeError('Illegal invocation');
        if (!c.sheet) { c.sheet = sheet; c.constructed = true; c.list = null; }
        return c;
      }
      // Replacing the element's text replaces its sheet (checked once per
      // DOM version: reading a large <style>'s text is not free).
      const v = N.domVersion();
      if (s.owner.localName === 'style' && s.checked !== v) {
        s.checked = v;
        const text = childText(s.owner);
        if (text !== s.base) {
          s.base = text;
          s.rules = splitRules(s.base);
          // (The CSSRuleList object stays the same: it is live.)
          relist(s);
        }
      } else if (s.owner.localName === 'link') {
        // A `<link>`'s rules: the text of the sheet the embedder loaded
        // for it (looked up again when any link's sheet changed).
        const e = N.linkSheetEpoch();
        if (s.checked !== e) {
          s.checked = e;
          const text = N.linkSheetText(s.owner) || '';
          if (text !== s.base) {
            s.base = text;
            s.rules = splitRules(text);
            relist(s);
          }
        }
      }
      return s;
    };
    const commit = (s) => {
      if (s.constructed) constructed.changed(s.sheet);
      else N.setCssom(s.owner, s.base, s.disabled ? '' : s.rules.join('\n'));
    };
    const isLink = (s) => !s.constructed && s.owner.localName === 'link';
    const SheetProto = G.CSSStyleSheet.prototype;
    const sheetMethods = {
      cssRules: {
        get() {
          const s = st(this);
          if (isLink(s)) {
            let cross = true;
            try { cross = new URL(s.owner.href).origin !== G.location.origin; } catch (e) { cross = true; }
            if (cross) throw new DOMException("Failed to read the 'cssRules' property from 'CSSStyleSheet': Cannot access rules", 'SecurityError');
          }
          if (!s.list) s.list = ruleList(s.rules.map(ruleIn(s)));
          return s.list;
        },
      },
      rules: { get() { return this.cssRules; } },
      media: {
        get() {
          const s = st(this);
          if (s.constructed) return mediaListFor(this, () => s.media || '', (t) => { s.media = t; });
          return mediaListFor(this, () => s.owner.getAttribute('media') || '', (t) => s.owner.setAttribute('media', t));
        },
        set(v) { this.media.mediaText = v; },
      },
      insertRule: {
        value: function insertRule(rule, index = 0) {
          if (arguments.length === 0) throw new TypeError("Failed to execute 'insertRule' on 'CSSStyleSheet': 1 argument required.");
          const s = st(this);
          index = index >>> 0;
          if (index > s.rules.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
          const text = parseOneRule(rule, false, namespaceText(s.rules));
          if (s.constructed && /^@import\b/i.test(text)) {
            throw new DOMException("Can't insert @import rules into a constructed stylesheet.", 'SyntaxError');
          }
          checkOrder(s.rules, index, text);
          s.rules.splice(index, 0, text);
          if (s.list) s.list.splice(index, 0, ruleIn(s)(text));
          if (!isLink(s)) commit(s);
          return index;
        },
      },
      deleteRule: {
        value: function deleteRule(index) {
          if (arguments.length === 0) throw new TypeError("Failed to execute 'deleteRule' on 'CSSStyleSheet': 1 argument required.");
          const s = st(this);
          index = index >>> 0;
          if (index >= s.rules.length) throw new DOMException('The index is out of range.', 'IndexSizeError');
          if (orderOf(s.rules[index]) === 2 && s.rules.some((r) => orderOf(r) === 3)) {
            throw new DOMException('Failed to delete the rule.', 'InvalidStateError');
          }
          s.rules.splice(index, 1);
          if (s.list) ruleParents.delete(s.list.splice(index, 1)[0]);
          if (!isLink(s)) commit(s);
        },
      },
      addRule: {
        value: function addRule(selector, style, index) {
          this.insertRule(`${selector} { ${style} }`, index === undefined ? st(this).rules.length : index);
          return -1;
        },
      },
      removeRule: { value: function removeRule(index = 0) { this.deleteRule(index); } },
      replaceSync: {
        value: function replaceSync(text) {
          const s = st(this);
          if (!s.constructed) throw new DOMException("Can't call replaceSync on non-constructed CSSStyleSheets.", 'NotAllowedError');
          s.rules = splitRules(String(text)).filter((r) => !/^@import\b/i.test(r));
          relist(s);
          commit(s);
        },
      },
    };
    for (const k of Object.keys(sheetMethods)) def(SheetProto, k, Object.assign({ enumerable: true }, sheetMethods[k]));
    class ElementSheet extends G.CSSStyleSheet {
      get ownerNode() { return st(this).owner; }
      get href() { const s = st(this); return isLink(s) ? s.owner.href : null; }
      get title() { return st(this).owner.getAttribute('title'); }
      get disabled() { return st(this).disabled; }
      set disabled(v) { const s = st(this); s.disabled = !!v; if (!isLink(s)) commit(s); }
      replaceSync() { throw new DOMException("Can't call replaceSync on non-constructed CSSStyleSheets.", 'NotAllowedError'); }
      replace() { return Promise.reject(new DOMException("Can't call replace on non-constructed CSSStyleSheets.", 'NotAllowedError')); }
    }
    const sheetOf = new WeakMap();
    const sheetFor = (el) => {
      if (!el.isConnected) return null;
      if (el.localName === 'link' && !/(^|\s)stylesheet(\s|$)/i.test(el.getAttribute('rel') || '')) return null;
      if (el.localName === 'style') {
        const t = el.getAttribute('type');
        if (t && t.toLowerCase() !== 'text/css') return null;
      }
      let sheet = sheetOf.get(el);
      if (!sheet) {
        sheet = new ElementSheet();
        const base = el.localName === 'style' ? childText(el) : '';
        owned.set(sheet, { sheet, owner: el, base, rules: splitRules(base), disabled: false });
        sheetOf.set(el, sheet);
      }
      return sheet;
    };
    getter(HTMLStyleElement.prototype, 'sheet', function () { return sheetFor(this); });
    if (G.HTMLLinkElement) getter(HTMLLinkElement.prototype, 'sheet', function () { return sheetFor(this); });
    if (G.SVGStyleElement) getter(SVGStyleElement.prototype, 'sheet', function () { return sheetFor(this); });
    class StyleSheetList {
      constructor(token, items) {
        if (token !== illegal) illegal();
        Object.defineProperty(this, '_items', { value: items });
        for (let i = 0; i < items.length; i++) Object.defineProperty(this, i, { value: items[i], enumerable: true, configurable: true });
      }
      get length() { return this._items.length; }
      item(i) { return this._items[i >>> 0] || null; }
      [Symbol.iterator]() { return this._items[Symbol.iterator](); }
    }
    const listFor = (root) => new StyleSheetList(illegal,
      Array.from(root.querySelectorAll('style, link[rel~="stylesheet" i]')).map(sheetFor).filter(Boolean));
    if (missing('StyleSheetList')) global('StyleSheetList', StyleSheetList);
    getter(Document.prototype, 'styleSheets', function () { return listFor(this); });
    if (G.ShadowRoot) getter(ShadowRoot.prototype, 'styleSheets', function () { return listFor(this); });
  }

  // ------------------------------------------------------------ Web Animations
  // https://drafts.csswg.org/web-animations-1/ — `element.animate()` and
  // the `Animation` / `KeyframeEffect` objects. Timing state (play, pause,
  // seek, playback rate, finish, cancel; promises and events) lives here;
  // the effect itself runs on the engine's document timeline, the same one
  // that runs CSS animations and transitions (`N.setAnimation`), so the
  // keyframes are interpolated every frame.
  if (G.Element && typeof N.setAnimation === 'function') {
    N.setHook('animationEvent', function (type, target, name, elapsed, pseudo) {
      const isT = type.startsWith('transition');
      const Ctor = (isT ? G.TransitionEvent : G.AnimationEvent) || Event;
      const init = { bubbles: true, cancelable: false, elapsedTime: elapsed, pseudoElement: pseudo };
      init[isT ? 'propertyName' : 'animationName'] = name;
      N.dispatch(target, new Ctor(type, init));
    });
  }
  if (G.Element && !('animate' in Element.prototype)) {
    const running = new Set();
    let nextUid = 1;
    // Keyframes in canonical form: [{ offset, easing, props: { css-name: value } }]
    // with computed offsets (Web Animations 1 §5.3.3, "processing a keyframes
    // argument" and "computing missing keyframe offsets").
    const normalizeFrames = (keyframes) => {
      const skip = new Set(['offset', 'easing', 'composite']);
      let frames = [];
      if (keyframes && typeof keyframes === 'object' && typeof keyframes[Symbol.iterator] === 'function') {
        for (const kf of keyframes) {
          if (!kf || typeof kf !== 'object') continue;
          const props = {};
          for (const k of Object.keys(kf)) if (!skip.has(k) && kf[k] != null) props[kebab(k)] = String(kf[k]);
          frames.push({ offset: kf.offset == null ? null : Number(kf.offset), easing: kf.easing ? String(kf.easing) : 'linear', props });
        }
      } else if (keyframes && typeof keyframes === 'object') {
        const byOffset = new Map();
        for (const k of Object.keys(keyframes)) {
          if (skip.has(k)) continue;
          const raw = keyframes[k];
          const vals = Array.isArray(raw) ? raw : [raw];
          const n = vals.length;
          vals.forEach((v, i) => {
            const off = n === 1 ? 1 : i / (n - 1);
            let f = byOffset.get(off);
            if (!f) { f = { offset: off, easing: 'linear', props: {} }; byOffset.set(off, f); }
            if (v != null) f.props[kebab(k)] = String(v);
          });
        }
        const eas = keyframes.easing;
        frames = Array.from(byOffset.values()).sort((a, b) => a.offset - b.offset);
        if (typeof eas === 'string') for (const f of frames) f.easing = eas;
        else if (Array.isArray(eas)) frames.forEach((f, i) => { if (eas.length) f.easing = String(eas[i % eas.length]); });
      }
      const n = frames.length;
      if (n === 1 && frames[0].offset == null) frames[0].offset = 1;
      if (n > 1) {
        if (frames[0].offset == null) frames[0].offset = 0;
        if (frames[n - 1].offset == null) frames[n - 1].offset = 1;
      }
      for (let i = 1; i < n; i++) {
        if (frames[i].offset != null) continue;
        let j = i;
        while (frames[j].offset == null) j++;
        const a = frames[i - 1].offset, b = frames[j].offset;
        for (let k = i; k < j; k++) frames[k].offset = a + (b - a) * (k - i + 1) / (j - i + 1);
        i = j;
      }
      return frames;
    };
    const finalFrame = (keyframes) => {
      const out = {};
      const skip = new Set(['offset', 'easing', 'composite']);
      if (Array.isArray(keyframes)) {
        for (const kf of keyframes) {
          if (!kf || typeof kf !== 'object') continue;
          for (const k of Object.keys(kf)) if (!skip.has(k)) out[k] = kf[k];
        }
      } else if (keyframes && typeof keyframes === 'object') {
        for (const k of Object.keys(keyframes)) {
          if (skip.has(k)) continue;
          const v = keyframes[k];
          out[k] = Array.isArray(v) ? v[v.length - 1] : v;
        }
      }
      return out;
    };
    const timingOf = (options) => {
      const t = typeof options === 'number' ? { duration: options } : Object.assign({}, options || {});
      const num = (v, d) => (typeof v === 'number' && !Number.isNaN(v) ? v : d);
      return {
        delay: num(t.delay, 0), endDelay: num(t.endDelay, 0), fill: t.fill || 'auto',
        iterations: t.iterations === undefined ? 1 : Number(t.iterations), duration: num(t.duration, 0),
        direction: t.direction || 'normal', easing: t.easing || 'linear', iterationStart: num(t.iterationStart, 0),
        id: t.id === undefined ? '' : String(t.id),
      };
    };
    // The time of the document timeline as scripts see it: read once per
    // task (until the next microtask checkpoint), as the timeline only
    // moves between tasks. Setting currentTime and reading the computed
    // style in one task then agree exactly, however fast the clock runs
    // meanwhile; the engine gets the same time (N.setAnimation).
    let frozenNow = null;
    const settled = Promise.resolve();
    const promiseThen = Promise.prototype.then;
    const perfNow = G.performance && typeof G.performance.now === 'function'
      ? G.performance.now.bind(G.performance) : () => 0;
    const thaw = () => { frozenNow = null; };
    const animationNow = () => {
      if (frozenNow === null) {
        frozenNow = perfNow();
        promiseThen.call(settled, thaw);
      }
      return frozenNow;
    };
    class AnimationTimeline {
      get currentTime() { return animationNow(); }
    }
    class DocumentTimeline extends AnimationTimeline {
      constructor(options) { super(); this._origin = options && options.originTime ? Number(options.originTime) : 0; }
      get currentTime() { return animationNow() - this._origin; }
    }
    const docTimeline = new DocumentTimeline();
    class AnimationEffect {
      getTiming() { return Object.assign({}, this._timing); }
      getComputedTiming() {
        const t = this._timing;
        const active = t.duration * t.iterations;
        return Object.assign({}, t, { endTime: t.delay + active + t.endDelay, activeDuration: active, localTime: null, progress: null, currentIteration: null });
      }
      updateTiming(timing = {}) {
        Object.assign(this._timing, timingOf(Object.assign(this.getTiming(), timing)));
        if (this._anim) { this._anim._sync(); if (this._anim._state === 'running') this._anim._schedule(); }
      }
    }
    class KeyframeEffect extends AnimationEffect {
      constructor(target, keyframes, options) {
        super();
        if (target instanceof KeyframeEffect) {
          this._target = target._target; this._frames = target._frames; this._timing = Object.assign({}, target._timing);
        } else {
          this._target = target || null; this._frames = keyframes || []; this._timing = timingOf(options);
        }
        this.composite = 'replace';
        this.pseudoElement = (options && typeof options === 'object' && options.pseudoElement) || null;
        this._anim = null;
      }
      get target() { return this._target; }
      set target(v) { this._target = v; if (this._anim) this._anim._sync(); }
      getKeyframes() {
        return normalizeFrames(this._frames).map((f) => {
          const out = { offset: f.offset, computedOffset: f.offset, easing: f.easing, composite: 'auto' };
          for (const k of Object.keys(f.props)) out[k.replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = f.props[k];
          return out;
        });
      }
      setKeyframes(f) { this._frames = f || []; if (this._anim) this._anim._sync(); }
    }
    class Animation extends EventTarget {
      constructor(effect = null, timeline = docTimeline) {
        super();
        this._effect = effect; this._timeline = timeline; this._state = 'idle'; this._rate = 1;
        this._timer = 0; this._applied = null; this._start = null; this._hold = null;
        this._uid = nextUid++;
        if (effect) effect._anim = this;
        this.id = effect && effect._timing ? effect._timing.id : '';
        this.onfinish = null; this.oncancel = null; this.onremove = null;
        this._newPromises();
      }
      _newPromises() {
        this._finished = new Promise((res, rej) => { this._resFinished = res; this._rejFinished = rej; });
        this._finished.catch(() => {});
        this._ready = Promise.resolve(this);
      }
      get effect() { return this._effect; }
      set effect(e) {
        if (this._effect) this._effect._anim = null;
        this._effect = e;
        if (e) e._anim = this;
        this._sync();
      }
      get timeline() { return this._timeline; }
      get playState() { return this._state; }
      get pending() { return false; }
      get replaceState() { return 'active'; }
      get playbackRate() { return this._rate; }
      set playbackRate(v) {
        const t = this.currentTime;
        this._rate = Number(v) || 0;
        if (t !== null && this._hold === null) this._start = animationNow() - t / (this._rate || 1);
        this._sync();
        if (this._state === 'running') this._schedule();
      }
      get finished() { return this._finished; }
      get ready() { return this._ready; }
      get startTime() { return this._start; }
      set startTime(v) { this._start = v === null ? null : Number(v); this._sync(); }
      _endTime() {
        const t = this._effect && this._effect._timing;
        if (!t) return 0;
        return Math.max(0, t.delay + t.duration * t.iterations + t.endDelay);
      }
      get currentTime() {
        if (this._state === 'idle') return null;
        if (this._hold !== null) return this._hold;
        if (this._start === null) return 0;
        return Math.min(this._endTime(), (animationNow() - this._start) * this._rate);
      }
      set currentTime(v) {
        if (v === null) return;
        if (this._hold !== null) this._hold = Number(v);
        this._start = animationNow() - Number(v) / (this._rate || 1);
        if (this._state === 'finished' && Number(v) < this._endTime()) { this._state = 'running'; this._hold = null; }
        this._sync();
        if (this._state === 'running') this._schedule();
      }
      // Hands the effect to the engine's document timeline.
      _sync() {
        const e = this._effect;
        const t = e && e._target;
        const live = this._state !== 'idle' && (this._state !== 'finished' || this._fill());
        if (!t || !live || !(t instanceof Element)) { N.removeAnimation(this._uid); return; }
        const tm = e._timing;
        const frames = normalizeFrames(e._frames).map((f) =>
          [f.offset, f.easing, Object.keys(f.props).map((k) => k + ':' + f.props[k]).join(';')]);
        const fill = tm.fill === 'auto' ? 'none' : tm.fill;
        const hold = this._hold !== null ? this._hold : (this._state === 'paused' ? (this.currentTime || 0) : null);
        N.setAnimation(this._uid, t, e.pseudoElement || '', frames,
          [tm.delay, tm.endDelay, tm.duration, tm.iterations, tm.iterationStart, tm.direction, fill, tm.easing],
          this._start, hold, this._rate, animationNow());
      }
      updatePlaybackRate(r) { this.playbackRate = r; }
      _schedule() {
        clearTimeout(this._timer);
        const end = this._endTime();
        if (!Number.isFinite(end) || this._rate <= 0) return;
        const remaining = Math.max(0, (end - this.currentTime) / this._rate);
        this._timer = setTimeout(() => this._complete(), remaining);
      }
      play() {
        if (this._state === 'finished' || this._state === 'idle') this._newPromises();
        this._start = animationNow() - (this._hold || 0) / (this._rate || 1);
        if (this._state === 'finished') this._start = animationNow();
        this._hold = null;
        this._state = 'running';
        running.add(this);
        this._sync();
        this._schedule();
      }
      pause() {
        if (this._state === 'idle' && !this._effect) return;
        this._hold = this.currentTime || 0;
        clearTimeout(this._timer);
        this._state = 'paused';
        running.add(this);
        this._sync();
      }
      reverse() { this._rate = -this._rate; this.play(); }
      persist() {}
      _fill() {
        const t = this._effect && this._effect._timing;
        return t && (t.fill === 'forwards' || t.fill === 'both');
      }
      _apply() {
        const target = this._effect && this._effect._target;
        if (!target || !target.style || !this._fill()) return;
        const frame = finalFrame(this._effect._frames);
        const saved = {};
        for (const k of Object.keys(frame)) {
          const prop = kebab(k);
          saved[prop] = [target.style.getPropertyValue(prop), target.style.getPropertyPriority(prop)];
          target.style.setProperty(prop, String(frame[k]));
        }
        this._applied = { target, saved };
      }
      _unapply() {
        const a = this._applied;
        if (!a) return;
        for (const prop of Object.keys(a.saved)) {
          const [v, p] = a.saved[prop];
          if (v) a.target.style.setProperty(prop, v, p); else a.target.style.removeProperty(prop);
        }
        this._applied = null;
      }
      commitStyles() {
        const target = this._effect && this._effect._target;
        if (!target || !target.style) return;
        const frame = finalFrame(this._effect._frames);
        for (const k of Object.keys(frame)) target.style.setProperty(kebab(k), String(frame[k]));
        this._applied = null;
      }
      _complete() {
        if (this._state !== 'running') return;
        clearTimeout(this._timer);
        this._state = 'finished';
        this._hold = this._endTime();
        this._sync();
        if (!this._fill()) running.delete(this);
        this._resFinished(this);
        const e = new (G.AnimationPlaybackEvent || Event)('finish', { currentTime: this._hold, timelineCurrentTime: animationNow() });
        this.dispatchEvent(e);
        if (typeof this.onfinish === 'function') this.onfinish.call(this, e);
      }
      finish() {
        if (!Number.isFinite(this._endTime())) throw new DOMException('Cannot finish an infinite animation.', 'InvalidStateError');
        if (this._state === 'finished') return;
        this._state = 'running';
        this._complete();
      }
      cancel() {
        if (this._state === 'idle') return;
        clearTimeout(this._timer);
        this._unapply();
        this._state = 'idle';
        N.removeAnimation(this._uid);
        this._hold = null; this._start = null;
        running.delete(this);
        this._rejFinished(new DOMException('The user aborted a request.', 'AbortError'));
        this._newPromises();
        const e = new (G.AnimationPlaybackEvent || Event)('cancel', {});
        this.dispatchEvent(e);
        if (typeof this.oncancel === 'function') this.oncancel.call(this, e);
      }
    }
    class AnimationPlaybackEvent extends Event {
      constructor(type, init = {}) {
        super(type, init);
        Object.defineProperty(this, 'currentTime', { value: init.currentTime === undefined ? null : init.currentTime, enumerable: true });
        Object.defineProperty(this, 'timelineTime', { value: init.timelineTime === undefined ? null : init.timelineTime, enumerable: true });
      }
    }
    method(Element.prototype, 'animate', function animate(keyframes, options) {
      const effect = new KeyframeEffect(this, keyframes, options);
      const a = new Animation(effect, docTimeline);
      if (options && typeof options === 'object' && options.id !== undefined) a.id = String(options.id);
      a.play();
      return a;
    });
    const list = (filter) => Array.from(running).filter((a) => a._state !== 'idle' && (a._state !== 'finished' || a._fill()) && filter(a));
    method(Element.prototype, 'getAnimations', function getAnimations(options) {
      const el = this;
      const sub = options && options.subtree;
      return list((a) => {
        const t = a._effect && a._effect._target;
        return t === el || (sub && t && el.contains(t));
      });
    });
    if (G.Document) {
      method(Document.prototype, 'getAnimations', function getAnimations() {
        const d = this;
        return list((a) => { const t = a._effect && a._effect._target; return t && t.ownerDocument === d; });
      });
      getter(Document.prototype, 'timeline', function () { return docTimeline; });
    }
    global('AnimationTimeline', AnimationTimeline);
    global('DocumentTimeline', DocumentTimeline);
    global('AnimationEffect', AnimationEffect);
    global('KeyframeEffect', KeyframeEffect);
    global('Animation', Animation);
    global('AnimationPlaybackEvent', AnimationPlaybackEvent);
  }
})
