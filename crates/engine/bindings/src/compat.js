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
  const { def } = N.shared;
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
  // (The slot is kept with the Content Security Policies: csp.rs.)
  // (`SVGElement` and `MathMLElement` take it from here: `N.htmlMembers`.)
  if (G.HTMLElement) {
    getter(HTMLElement.prototype, 'nonce', function () { return N.nonce(this); }, function (v) { N.setNonce(this, String(v)); });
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
    // https://drafts.csswg.org/cssom-view/#dom-htmlimageelement-x
    // (Transforms do not count, the scrolling of its ancestors does.)
    const corner = (img, axis, scroll) => {
      const g = N.shared.origin(img);
      if (!g) return 0;
      let at = g[axis];
      const root = img.ownerDocument.scrollingElement;
      for (let p = img.parentElement; p; p = p.parentElement) if (p !== root) at -= p[scroll];
      return Math.round(at);
    };
    getter(IP, 'x', function () { return corner(this, 0, 'scrollLeft'); });
    getter(IP, 'y', function () { return corner(this, 1, 'scrollTop'); });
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
  // The interfaces are installed natively (dom/svg.rs); their members are
  // in svg.js, loaded on first use: stubs here.
  if (G.SVGElement) N.lazySvg();

  // ------------------------------------------------------------ events
  const eventClass = (name, Base, fields) => {
    if (!missing(name) || !Base) return;
    const C = class extends Base {
      #values = [];
      static {
        fields.forEach(([k], i) => getter(this.prototype, k, function () { return this.#values[i]; }));
      }
      constructor(type, init = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to construct '${name}': 1 argument required, but only 0 present.`);
        super(type, init);
        for (const [k, d, long] of fields) {
          let value = init && init[k] !== undefined ? init[k] : d;
          // As Web IDL converts the members (strings that may be null aside).
          if (typeof d === 'string') value = String(value);
          else if (typeof d === 'boolean') value = Boolean(value);
          else if (long) value |= 0;
          else if (typeof d === 'number') {
            value = Number(value);
            if (!Number.isFinite(value)) throw new TypeError(`Failed to construct '${name}': '${k}' is not a finite number.`);
          }
          this.#values.push(value);
        }
      }
    };
    Object.defineProperty(C, 'name', { value: name });
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    global(name, C);
  };
  // https://drafts.csswg.org/css-animations/#interface-animationevent
  eventClass('AnimationEvent', G.Event, [['animationName', ''], ['elapsedTime', 0], ['pseudoElement', ''], ['animation', null]]);
  eventClass('TransitionEvent', G.Event, [['propertyName', ''], ['elapsedTime', 0], ['pseudoElement', ''], ['animation', null]]);
  // https://w3c.github.io/pointerevents/#pointerevent-interface (mouse only)
  eventClass('PointerEvent', G.MouseEvent, [['pointerId', 0, true], ['width', 1], ['height', 1], ['pressure', 0],
    ['tangentialPressure', 0], ['tiltX', 0, true], ['tiltY', 0, true], ['twist', 0, true], ['altitudeAngle', Math.PI / 2],
    ['azimuthAngle', 0], ['pointerType', ''], ['isPrimary', false]]);
  if (G.PointerEvent && !G.PointerEvent.prototype.getCoalescedEvents) {
    method(G.PointerEvent.prototype, 'getCoalescedEvents', function getCoalescedEvents() { return []; });
    method(G.PointerEvent.prototype, 'getPredictedEvents', function getPredictedEvents() { return []; });
  }
  eventClass('DragEvent', G.MouseEvent, [['dataTransfer', null]]);
  eventClass('StorageEvent', G.Event, [['key', null], ['oldValue', null], ['newValue', null], ['url', ''], ['storageArea', null]]);
  eventClass('MediaQueryListEvent', G.Event, [['media', ''], ['matches', false]]);
  // https://w3c.github.io/webappsec-csp/#violation-events
  if (G.Event && !G.SecurityPolicyViolationEvent) {
    const VIOLATIONS = new WeakMap();
    const usv = (v) => String(v).toWellFormed();
    const MEMBERS = [['documentURI', usv, ''], ['referrer', usv, ''], ['blockedURI', usv, ''],
      ['violatedDirective', String, ''], ['effectiveDirective', String, ''], ['originalPolicy', String, ''],
      ['sourceFile', usv, ''], ['sample', String, ''],
      ['disposition', (v) => enumOf(v, ['enforce', 'report']), 'enforce'],
      ['statusCode', (v) => new Uint16Array([v])[0], 0], ['lineNumber', (v) => v >>> 0, 0], ['columnNumber', (v) => v >>> 0, 0]];
    const enumOf = (v, values) => {
      const s = String(v);
      if (!values.includes(s)) {
        throw new TypeError(`Failed to construct 'SecurityPolicyViolationEvent': The provided value '${s}' is not a valid enum value of type SecurityPolicyViolationEventDisposition.`);
      }
      return s;
    };
    class SecurityPolicyViolationEvent extends G.Event {
      constructor(type, eventInitDict = undefined) {
        if (arguments.length < 1) throw new TypeError("Failed to construct 'SecurityPolicyViolationEvent': 1 argument required, but only 0 present.");
        super(type, eventInitDict);
        const o = eventInitDict === undefined || eventInitDict === null ? {} : eventInitDict;
        const state = {};
        // (The members of a dictionary are read in this order.)
        for (const [name, convert, initial] of MEMBERS.toSorted((a, b) => (a[0] < b[0] ? -1 : 1))) {
          const v = o[name];
          state[name] = v === undefined ? initial : convert(v);
        }
        VIOLATIONS.set(this, state);
      }
    }
    for (const [name] of MEMBERS) {
      const { get } = Object.getOwnPropertyDescriptor({
        get [name]() {
          const state = VIOLATIONS.get(this);
          if (!state) throw new TypeError('Illegal invocation');
          return state[name];
        },
      }, name);
      getter(SecurityPolicyViolationEvent.prototype, name, get);
    }
    Object.defineProperty(SecurityPolicyViolationEvent.prototype, Symbol.toStringTag, { value: 'SecurityPolicyViolationEvent', configurable: true });
    Object.defineProperty(G, 'SecurityPolicyViolationEvent', { value: SecurityPolicyViolationEvent, writable: true, configurable: true, enumerable: false });
  }
  if (G.SecurityPolicyViolationEvent) {
    const Violation = G.SecurityPolicyViolationEvent;
    // The event of a violation whose report has this body.
    N.registerRealmHook('violation', (b) => {
      const e = new Violation('securitypolicyviolation', {
        bubbles: true, composed: true, documentURI: b.documentURL, referrer: b.referrer, blockedURI: b.blockedURL,
        violatedDirective: b.effectiveDirective, effectiveDirective: b.effectiveDirective, originalPolicy: b.originalPolicy,
        sourceFile: b.sourceFile || '', sample: b.sample, disposition: b.disposition, statusCode: b.statusCode,
        lineNumber: b.lineNumber || 0, columnNumber: b.columnNumber || 0,
      });
      N.trusted(e);
      return e;
    });
  }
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
    for (const P of [G.HTMLElement && HTMLElement.prototype, G.Document && Document.prototype, G.Window && Window.prototype]) {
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
  // The members of GlobalEventHandlers and HTMLOrSVGElement defined here
  // and in prelude.js, for `SVGElement` and `MathMLElement`.
  if (G.HTMLElement && G.SVGElement) N.htmlMembers();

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
        N.beacon();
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

  // ------------------------------------------------------------ visualViewport
  // https://drafts.csswg.org/cssom-view/#the-visualviewport-interface (no pinch zoom)
  if (missing('visualViewport')) {
    class VisualViewport extends EventTarget {
      #offset = 0;
      constructor(token = null) { if (token !== illegal) illegal(); super(); }
      get offsetLeft() { return this.#offset; }
      get offsetTop() { return this.#offset; }
      get pageLeft() { return this.#offset + G.scrollX; }
      get pageTop() { return this.#offset + G.scrollY; }
      get width() { return this.#offset + this.#width(); }
      get height() { return this.#offset + G.innerHeight; }
      get scale() { return this.#offset + 1; }
      #width() { return G.document && G.document.documentElement ? G.document.documentElement.clientWidth || G.innerWidth : G.innerWidth; }
    }
    Object.defineProperty(VisualViewport.prototype, Symbol.toStringTag, { value: 'VisualViewport', configurable: true });
    handlerProp(VisualViewport.prototype, 'resize');
    handlerProp(VisualViewport.prototype, 'scroll');
    // (Never fired: this viewport does not scroll in the layout viewport.)
    handlerProp(VisualViewport.prototype, 'scrollend');
    const vv = new VisualViewport(illegal);
    G.addEventListener('resize', () => vv.dispatchEvent(new Event('resize')));
    G.addEventListener('scroll', () => vv.dispatchEvent(new Event('scroll')), { passive: true });
    global('VisualViewport', VisualViewport);
    global('visualViewport', vv);
  }

  // ------------------------------------------------------------ CSSOM View: zoom, scroll container
  if (G.Element) {
    // The parent in the flat tree.
    const flatParent = (el) => {
      if (el.assignedSlot) return el.assignedSlot;
      const p = el.parentNode;
      return p && p.nodeType === 11 ? p.host || null : p && p.nodeType === 1 ? p : null;
    };
    const hasBox = (el) => el.isConnected && !['none', 'contents'].includes(G.getComputedStyle(el).display) && !!el.getClientRects().length;
    // https://drafts.csswg.org/cssom-view/#dom-element-currentcsszoom
    getter(Element.prototype, 'currentCSSZoom', function () {
      if (!(this instanceof Element)) throw new TypeError('Illegal invocation');
      let zoom = this.isConnected ? 1 : 0;
      for (let el = this; el && zoom; el = flatParent(el)) {
        const cs = G.getComputedStyle(el);
        if (cs.display === 'none') return 1;
        zoom *= parseFloat(cs.zoom) || 1;
      }
      return zoom || 1;
    });
    // Whether `el` is in the tree of `from` or in one around it.
    const inScope = (from, el) => {
      const root = el.getRootNode();
      for (let n = from; n; n = n.host) if ((n = n.getRootNode()) === root) return true;
      return false;
    };
    // https://drafts.csswg.org/cssom-view/#dom-htmlelement-scrollparent
    const holdsFixed = (cs) => ['transform', 'translate', 'rotate', 'scale', 'perspective', 'filter', 'backdropFilter']
      .some((k) => cs[k] && cs[k] !== 'none') || /paint|layout|strict|content/.test(cs.contain) || cs.contentVisibility === 'auto'
      || /(^|,\s*)(transform|translate|rotate|scale|perspective|filter|backdrop-filter|contain)(,|$)/.test(cs.willChange);
    method(HTMLElement.prototype, 'scrollParent', function scrollParent() {
      const doc = this.ownerDocument, root = doc.documentElement, scrolling = doc.scrollingElement;
      if (this === root || this === scrolling || !hasBox(this)) return null;
      let { position } = G.getComputedStyle(this);
      // (`el` is what contains the box looked at last.)
      for (let el = flatParent(this); el; el = flatParent(el)) {
        const cs = G.getComputedStyle(el);
        if (cs.display === 'contents') continue;
        const fixed = holdsFixed(cs);
        if (position === 'fixed' && !fixed) continue;
        if (position === 'absolute' && !fixed && cs.position === 'static') continue;
        if (el === root) break;
        // (The overflow of the body goes to the viewport if the root's is visible.)
        const scrolls = !/visible|clip/.test(cs.overflowX) && !(el === doc.body && G.getComputedStyle(root).overflowX === 'visible');
        // Those in shadow trees `this` is not in stay hidden from it.
        if (scrolls && inScope(this, el)) return el;
        position = cs.position;
      }
      return position === 'fixed' ? null : scrolling;
    });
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
    // An `@scope` prelude, `[(<scope-start>)]? [to (<scope-end>)]?`: the
    // selector lists serialized ({ start, end }, null when absent), or null
    // when invalid. Roots and limits are elements: no pseudo-elements.
    const scopePrelude = (t) => {
      let s = t.trim();
      const out = { start: null, end: null };
      const paren = () => {
        let depth = 0;
        for (let i = 0; i < s.length; i++) {
          const c = s[i];
          if (c === '\\') { i++; continue; }
          if (c === '(') depth++;
          else if (c === ')' && --depth === 0) {
            const v = s.slice(1, i);
            s = s.slice(i + 1).trim();
            return v;
          }
        }
        return null;
      };
      const list = (v, relative) => {
        const r = N.cssSelector(v, relative ? 1 : 0, '');
        return r === null || /::|:(before|after|first-line|first-letter)\b/i.test(r) ? null : r;
      };
      if (s[0] === '(') {
        const v = paren();
        if (v === null || (out.start = list(v, false)) === null) return null;
      }
      if (s) {
        const m = /^to\s*(?=\()/i.exec(s);
        if (!m) return null;
        s = s.slice(m[0].length);
        const v = paren();
        if (v === null || (out.end = list(v, true)) === null) return null;
      }
      return s ? null : out;
    };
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
      if (name === 'scope') return blockStart(r) >= 0 && scopePrelude(r.slice(m[0].length, blockStart(r))) !== null;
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
    const blockStart = (t) => N.cssBlockStart(t);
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
      const out = N.cssSplitRules(text, whole);
      return whole ? out : keepRules(out, nested);
    };
    // `s.rules`, split from `text` when first read: most scripts that get
    // at a sheet only look at its `href`, `ownerNode` or `disabled`.
    const lazyRules = (s, text) => Object.defineProperty(s, 'rules', {
      configurable: true,
      enumerable: true,
      get() { return (this.rules = splitRules(text)); },
      set(rules) { Object.defineProperty(this, 'rules', { value: rules, writable: true, configurable: true, enumerable: true }); },
    });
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
        if (p.rule instanceof CSSStyleRule || p.rule instanceof CSSScopeRule) return true;
      }
      return false;
    };
    // Whether the rules inside `r` have relative selectors (in a style
    // rule, or in an `@scope` rule: relative to the scoping root).
    const nestsRules = (r) => r instanceof CSSStyleRule || r instanceof CSSScopeRule || inStyleRule(r);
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
          l = ruleList(splitRules(inner(srcText(this)), false, nestsRules(this))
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
        const text = parseOneRule(rule, nestsRules(this));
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
    // The live declarations of a rule: `write` gets their text after a
    // change.
    const ruleStyleFor = (rule, decls, write) => {
      let p = ruleStyles.get(rule);
      if (p) return p;
      const d = G.document.createElement('div');
      fillDecls(d, decls);
      const decl = d.style;
      const sync = () => write((d.getAttribute('style') || '').trim());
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
      ruleStyles.set(rule, p);
      return p;
    };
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
        return ruleStyleFor(this, blockParts(inner(srcText(this))).decls, (body) => {
          ruleChanged(this, `${this.selectorText} { ${body}${body ? ' ' : ''}}`);
        });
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
    const scopeOf = (r) => {
      const t = srcText(r);
      return scopePrelude(t.slice(6, blockStart(t))) || { start: null, end: null };
    };
    class CSSScopeRule extends CSSGroupingRule {
      get type() { return 0; }
      get start() { return scopeOf(this).start; }
      get end() { return scopeOf(this).end; }
      get cssText() {
        const { start, end } = scopeOf(this);
        return groupText(`@scope${start !== null ? ` (${start})` : ''}${end !== null ? ` to (${end})` : ''}`, this);
      }
    }
    class CSSSupportsRule extends CSSConditionRule {
      get type() { return 12; }
      get cssText() { return groupText(`@supports ${this.conditionText}`, this); }
    }
    // `@import url [layer] [supports()] [media]`: the media part.
    const LAYER_NAME = /^(?:-?[A-Za-z_\u0080-￿]|--|\\[^\n])(?:[-\w\u0080-￿]|\\[^\n])*(?:\.(?:-?[A-Za-z_\u0080-￿]|--|\\[^\n])(?:[-\w\u0080-￿]|\\[^\n])*)*$/;
    // The end of the () block that starts at `t[i]`, past strings.
    const parenEnd = (t, i) => {
      let depth = 0;
      for (let q = null; i < t.length; i++) {
        const c = t[i];
        if (c === '\\') i++;
        else if (q) { if (c === q) q = null; }
        else if (c === '"' || c === "'") q = c;
        else if (c === '(') depth++;
        else if (c === ')' && --depth === 0) return i + 1;
      }
      return t.length;
    };
    // `url("..." cross-origin(...) integrity(...) referrer-policy(...))`: the
    // string and the request modifiers (serialized in this order).
    const MODIFIER = /[-a-z]+\((?:[^()"']|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')*\)/gi;
    const MODIFIED_URL = new RegExp(`^url\\(\\s*("(?:[^"\\\\]|\\\\.)*"|'(?:[^'\\\\]|\\\\.)*')\\s*((?:${MODIFIER.source}\\s*)+)\\)$`, 'i');
    const importParts = (t) => {
      const m = /^@import\s*(url\((?:[^()"']|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|\([^)]*\))*\)|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')\s*/i.exec(t);
      if (!m) return { head: t.replace(/;\s*$/, ''), href: '', modifiers: [], layer: null, supports: null, media: '' };
      let rest = t.slice(m[0].length).replace(/;\s*$/, '').trim();
      const u = MODIFIED_URL.exec(m[1]);
      const out = { head: m[0].trim(), href: cssUrl(u ? u[1] : m[1]), modifiers: u ? u[2].match(MODIFIER).sort() : [], layer: null, supports: null, media: '' };
      const l = /^layer(?![-\w\u0080-￿])/i.exec(rest);
      if (l) {
        const end = rest[5] === '(' ? parenEnd(rest, 5) : 5;
        const name = rest[5] === '(' ? rest.slice(6, end - 1).trim() : '';
        if (end === 5 || LAYER_NAME.test(name)) {
          out.layer = name;
          out.head += ` layer${name ? `(${name})` : ''}`;
          rest = rest.slice(end).trim();
        }
      }
      if (/^supports\(/i.test(rest)) {
        const end = parenEnd(rest, 8);
        out.supports = rest.slice(9, end - 1).trim();
        out.head += ` supports(${out.supports})`;
        rest = rest.slice(end).trim();
      }
      out.media = rest;
      return out;
    };
    // The URL a `url()` or a string holds.
    const cssUrl = (text) => {
      const u = /^url\(\s*([^]*?)\s*\)$/i.exec(text);
      const uri = u ? u[1] : text;
      return /^["']/.test(uri) ? uri.slice(1, -1).replace(/\\(.)/g, '$1') : uri;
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
      // (Not the attribute: a policy may forbid that.)
      d.style.cssText = '';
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
        getPrototypeOf: (o) => (descriptors ? CSSPageDescriptors.prototype : Reflect.getPrototypeOf(o)),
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
      get href() { return importParts(srcText(this)).href; }
      get layerName() { return importParts(srcText(this)).layer; }
      get supportsText() { return importParts(srcText(this)).supports; }
      get cssText() {
        const { href, modifiers, layer, supports } = importParts(srcText(this));
        const media = this.media.mediaText;
        return `@import url(${[serializeString(href), ...modifiers].join(' ')})${layer === null ? '' : layer ? ` layer(${layer})` : ' layer'}` +
          `${supports === null ? '' : ` supports(${supports})`}${media ? ` ${media}` : ''};`;
      }
    }
    // The attributes of a descriptor block's interface, defined when the
    // interface is first used (the blocks answer for themselves).
    const descriptorAttributes = (C, names) => () => {
      for (const n of names) {
        const camel = n.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
        for (const attribute of camel === n ? [n] : [camel, n]) {
          Object.defineProperty(C.prototype, attribute, Object.getOwnPropertyDescriptor({
            get [attribute]() { return this.getPropertyValue(n); },
            set [attribute](v) { this.setProperty(n, v === null ? '' : `${v}`); },
          }, attribute));
        }
      }
    };
    // `@font-face`: its descriptors, checked and serialized natively.
    const FONT_FACE_DESCRIPTORS = ['src', 'font-family', 'font-style', 'font-weight', 'font-stretch', 'font-width', 'size-adjust',
      'unicode-range', 'font-feature-settings', 'font-variation-settings', 'font-display', 'ascent-override', 'descent-override',
      'line-gap-override'];
    const fontFaceStyles = new WeakMap();
    const fontFaceStyleFor = (rule) => {
      let p = fontFaceStyles.get(rule);
      if (p) return p;
      const values = new Map();
      // (`font-stretch` is the legacy name of `font-width`.)
      const key = (n) => { n = String(n).toLowerCase(); return n === 'font-width' ? 'font-stretch' : n; };
      const put = (n, v) => {
        const value = IMPORTANT.test(v) ? null : N.fontDescriptor(n, v.trim());
        if (value === null) return false;
        values.delete(n);
        values.set(n, value);
        return true;
      };
      const load = (list) => {
        values.clear();
        for (const t of list) {
          const c = t.indexOf(':');
          if (c > 0) put(key(t.slice(0, c).trim()), t.slice(c + 1));
        }
      };
      load(blockParts(inner(srcText(rule))).decls);
      const text = () => [...values].map(([k, v]) => `${k}: ${v};`).join(' ');
      const sync = () => { const b = text(); ruleChanged(rule, `@font-face { ${b}${b ? ' ' : ''}}`); };
      const methods = {
        getPropertyValue(property) { return values.get(key(property)) || ''; },
        getPropertyPriority(property) { return ''; },
        setProperty(property, value, priority = '') {
          const n = key(property);
          const v = value === null ? '' : String(value);
          if (priority !== null && String(priority) !== '') return;
          if (v === '' ? values.delete(n) : put(n, v)) sync();
        },
        removeProperty(property) {
          const old = values.get(key(property)) || '';
          if (values.delete(key(property))) sync();
          return old;
        },
        item(index) { return [...values.keys()][index >>> 0] || ''; },
        [Symbol.iterator]() { return [...values.keys()][Symbol.iterator](); },
      };
      const own = (k) => typeof k === 'string' && FONT_FACE_DESCRIPTORS.includes(tryName(k));
      p = new Proxy(Object.create(CSSFontFaceDescriptors.prototype), {
        get: (o, k, self) => {
          if (Object.prototype.hasOwnProperty.call(methods, k)) return methods[k];
          if (k === 'cssText') return text();
          if (k === 'length') return values.size;
          if (k === 'parentRule') return rule;
          if (isIndex(k)) return [...values.keys()][+k];
          if (own(k)) return values.get(key(tryName(k))) || '';
          return k === 'constructor' || typeof k === 'symbol' ? Reflect.get(o, k, self) : undefined;
        },
        set: (o, k, v) => {
          if (k === 'cssText') { load(blockParts(String(v)).decls); sync(); }
          else if (own(k)) methods.setProperty(tryName(k), v);
          else if (k !== 'length' && k !== 'parentRule' && !isIndex(k)) return Reflect.defineProperty(o, k, { value: v, writable: true, enumerable: true, configurable: true });
          return true;
        },
        has: (o, k) => own(k) || (isIndex(k) ? +k < values.size : Reflect.has(o, k)),
      });
      fontFaceStyles.set(rule, p);
      return p;
    };
    class CSSFontFaceRule extends BaseRule {
      get type() { return 5; }
      get style() { return fontFaceStyleFor(this); }
      set style(v) { this.style.cssText = v; }
      get cssText() {
        const b = fontFaceStyleFor(this).cssText;
        return `@font-face { ${b}${b ? ' ' : ''}}`;
      }
    }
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
    class CSSFontFaceDescriptors extends StyleDeclaration {}
    class CSSPageDescriptors extends StyleDeclaration {}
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
    // `@keyframes`. A keyframe selector list serialized (`from, 50%` is
    // `0%, 50%`), or null when it is invalid.
    const keyText = (text) => {
      const out = [];
      for (const part of String(text).split(',')) {
        const m = /^(?:(cover|contain|entry|exit|entry-crossing|exit-crossing|scroll)\s+)?([-+]?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?)%$/i.exec(part.trim());
        const word = part.trim().toLowerCase();
        if (word === 'from') out.push('0%');
        else if (word === 'to') out.push('100%');
        else if (m && (m[1] || (+m[2] >= 0 && +m[2] <= 100))) out.push(`${m[1] ? m[1].toLowerCase() + ' ' : ''}${+m[2] + 0}%`);
        else return null;
      }
      return out.join(', ');
    };
    class CSSKeyframeRule extends BaseRule {
      get type() { return 8; }
      get keyText() {
        const t = srcText(this);
        return keyText(t.slice(0, blockStart(t))) || '';
      }
      set keyText(v) {
        const k = keyText(v);
        if (k === null) throw new DOMException(`Failed to set the 'keyText' property on 'CSSKeyframeRule': '${v}' is invalid.`, 'SyntaxError');
        const t = srcText(this);
        ruleChanged(this, `${k} ${t.slice(blockStart(t))}`);
      }
      get style() {
        // (Important declarations are not valid in a keyframe.)
        return ruleStyleFor(this, blockParts(inner(srcText(this))).decls.filter((d) => !IMPORTANT.test(d)), (body) => {
          ruleChanged(this, `${this.keyText} { ${body}${body ? ' ' : ''}}`);
        });
      }
      set style(v) { this.style.cssText = v; }
      get cssText() {
        const b = this.style.cssText;
        return `${this.keyText} { ${b}${b ? ' ' : ''}}`;
      }
    }
    // The keyframe rules of a block's text (those with an invalid selector
    // are dropped, as the parser does).
    const keyframesIn = (text) => blockParts(text).rules
      .filter((t) => t[0] !== '@' && blockStart(t) >= 0 && keyText(t.slice(0, blockStart(t))) !== null);
    // The indexed properties of a CSSKeyframesRule.
    const keyframeIndexes = (rule, list, before) => {
      for (let i = before; i < list.length; i++) {
        Object.defineProperty(rule, i, { get: () => list[i], enumerable: true, configurable: true });
      }
      for (let i = list.length; i < before; i++) delete rule[i];
    };
    const lastKeyframe = (rule, select) => {
      const k = keyText(select);
      return k === null ? -1 : rule.cssRules.map((r) => r.keyText).lastIndexOf(k);
    };
    class CSSKeyframesRule extends BaseRule {
      get type() { return 7; }
      get name() {
        const t = srcText(this);
        const name = t.slice(/^@[-\w]+/.exec(t)[0].length, blockStart(t)).trim();
        return /^["']/.test(name) ? cssUrl(name) : name.replace(/\\([0-9a-fA-F]{1,6})\s?|\\([^])/g, (_, h, c) => (h ? String.fromCodePoint(parseInt(h, 16)) : c));
      }
      set name(v) {
        const t = srcText(this);
        ruleChanged(this, `${/^@[-\w]+/.exec(t)[0]} ${keyframesName(`${v}`)} ${t.slice(blockStart(t))}`);
      }
      get cssRules() {
        let l = groupLists.get(this);
        if (!l) {
          l = ruleList(keyframesIn(inner(srcText(this))).map((t) => new CSSKeyframeRule(t)));
          for (const r of l) ruleParents.set(r, { rule: this });
          groupLists.set(this, l);
          keyframeIndexes(this, l, 0);
        }
        return l;
      }
      get length() { return this.cssRules.length; }
      appendRule(rule) {
        const l = this.cssRules;
        if (arguments.length === 0) throw new TypeError("Failed to execute 'appendRule' on 'CSSKeyframesRule': 1 argument required, but only 0 present.");
        const text = `${rule}`;
        const parts = blockParts(text);
        if (parts.decls.length || parts.rules.length !== 1 || !parts.rules[0].endsWith('}')) return;
        const [t] = keyframesIn(text);
        if (t === undefined) return;
        const r = new CSSKeyframeRule(t);
        ruleParents.set(r, { rule: this });
        l.push(r);
        keyframeIndexes(this, l, l.length - 1);
        regroup(this);
      }
      deleteRule(select) {
        if (arguments.length === 0) throw new TypeError("Failed to execute 'deleteRule' on 'CSSKeyframesRule': 1 argument required, but only 0 present.");
        const l = this.cssRules;
        const i = lastKeyframe(this, select);
        if (i < 0) return;
        ruleParents.delete(l[i]);
        l.splice(i, 1);
        keyframeIndexes(this, l, l.length + 1);
        regroup(this);
      }
      findRule(select) {
        if (arguments.length === 0) throw new TypeError("Failed to execute 'findRule' on 'CSSKeyframesRule': 1 argument required, but only 0 present.");
        return this.cssRules[lastKeyframe(this, select)] || null;
      }
      get cssText() { return groupText(`${/^@[-\w]+/.exec(srcText(this))[0].toLowerCase()} ${keyframesName(this.name)}`, this); }
    }
    // A `<keyframes-name>`: an identifier, unless it would be a keyword.
    const keyframesName = (name) => (name === '' || name.toLowerCase() === 'none' || CSS_WIDE.has(name.toLowerCase())
      ? serializeString(name) : serializeIdent(name));
    // `@container [<container-name>? <container-query>?]#`.
    const containerConditions = (r) => {
      const t = srcText(r);
      const text = t.slice(10, blockStart(t)).replace(/\/\*[^]*?\*\//g, ' ');
      const parts = [];
      let start = 0;
      for (let i = 0; i <= text.length; i++) {
        if (text[i] === '(') i = parenEnd(text, i) - 1;
        else if (i >= text.length || text[i] === ',') { parts.push(text.slice(start, i).trim().replace(/\s+/g, ' ')); start = i + 1; }
      }
      return parts.map((p) => {
        const m = /^((?:[-\w\u0080-￿]|\\[^\n])+)(?=\s|$)/.exec(p);
        const name = m && !/^(not|and|or)$/i.test(m[1]) ? m[1] : '';
        return { name, query: p.slice(name.length).trim() };
      });
    };
    const containerLists = new WeakMap();
    class CSSContainerRule extends CSSConditionRule {
      get type() { return 0; }
      get containerName() { const c = this.conditions; return c.length === 1 ? c[0].name : ''; }
      get containerQuery() { const c = this.conditions; return c.length === 1 ? c[0].query : ''; }
      get conditions() {
        let c = containerLists.get(this);
        if (!c) containerLists.set(this, c = Object.freeze(containerConditions(this)));
        return c;
      }
      get conditionText() { return this.conditions.map((c) => (c.name && c.query ? `${c.name} ${c.query}` : c.name || c.query)).join(', '); }
      get cssText() { return groupText(`@container ${this.conditionText}`, this); }
    }
    // `@layer <layer-name>? { … }` and `@layer <layer-name>#;`.
    class CSSLayerBlockRule extends CSSGroupingRule {
      get type() { return 0; }
      get name() {
        const t = srcText(this);
        return t.slice(6, blockStart(t)).trim();
      }
      get cssText() { return groupText(`@layer${this.name ? ` ${this.name}` : ''}`, this); }
    }
    const layerNames = new WeakMap();
    class CSSLayerStatementRule extends BaseRule {
      get type() { return 0; }
      get nameList() {
        let l = layerNames.get(this);
        if (!l) layerNames.set(this, l = Object.freeze(srcText(this).slice(6).replace(/;\s*$/, '').split(',').map((n) => n.trim())));
        return l;
      }
      get cssText() { return `@layer ${this.nameList.join(', ')};`; }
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
      if (/^@scope\b/i.test(t)) return new CSSScopeRule(t);
      if (/^@container\b/i.test(t)) return new CSSContainerRule(t);
      if (/^@layer\b/i.test(t)) return blockStart(t) < 0 ? new CSSLayerStatementRule(t) : new CSSLayerBlockRule(t);
      if (/^@(-(webkit|moz|o|ms)-)?font-feature-values\b/i.test(t)) return new CSSFontFeatureValuesRule(t);
      switch (ruleKind(t)) {
        case 1: return new CSSStyleRule(t);
        case 3: return new CSSImportRule(t);
        case 4: return new CSSMediaRule(t);
        case 5: return new CSSFontFaceRule(t);
        case 7: {
          const r = new CSSKeyframesRule(t);
          void r.cssRules; // Its indexed properties.
          return r;
        }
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
      ['CSSPositionTryRule', CSSPositionTryRule], ['CSSScopeRule', CSSScopeRule], ['CSSKeyframeRule', CSSKeyframeRule],
      ['CSSContainerRule', CSSContainerRule], ['CSSLayerBlockRule', CSSLayerBlockRule], ['CSSLayerStatementRule', CSSLayerStatementRule]]) {
      def(c.prototype, Symbol.toStringTag, { value: n, enumerable: false });
      if (missing(n)) global(n, c);
    }
    for (const [n, c, names] of [['CSSPositionTryDescriptors', CSSPositionTryDescriptors, [...POSITION_TRY_PROPS]],
      ['CSSFontFaceDescriptors', CSSFontFaceDescriptors, FONT_FACE_DESCRIPTORS],
      ['CSSPageDescriptors', CSSPageDescriptors, ['margin', 'margin-top', 'margin-right', 'margin-bottom', 'margin-left', ...PAGE_DESCRIPTORS]]]) {
      def(c.prototype, Symbol.toStringTag, { value: n, enumerable: false });
      N.lazyGlobal(n, c, descriptorAttributes(c, names));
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
          lazyRules(s, text);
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
            lazyRules(s, text);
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
      if (el.localName === 'link' && (el.hasAttribute('disabled')
        || !/(^|\s)stylesheet(\s|$)/i.test(el.getAttribute('rel') || ''))) return null;
      if (el.localName === 'style') {
        const t = el.getAttribute('type');
        if (t && t.toLowerCase() !== 'text/css') return null;
        if (N.styleRefused(el)) return null;
      }
      let sheet = sheetOf.get(el);
      if (!sheet) {
        sheet = new ElementSheet();
        const base = el.localName === 'style' ? childText(el) : '';
        owned.set(sheet, lazyRules({ sheet, owner: el, base, disabled: false }, base));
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

  // ------------------------------------------------------------ animation events
  // (Web Animations are in animations.js.)
  if (G.Element) {
    N.setHook('animationEvent', function (type, target, name, elapsed, pseudo) {
      const isT = type.startsWith('transition');
      const Ctor = (isT ? G.TransitionEvent : G.AnimationEvent) || Event;
      const init = { bubbles: true, cancelable: false, elapsedTime: elapsed, pseudoElement: pseudo };
      init[isT ? 'propertyName' : 'animationName'] = name;
      N.dispatch(target, new Ctor(type, init));
    });
  }
})
