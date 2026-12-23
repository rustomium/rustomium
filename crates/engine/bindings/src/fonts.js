// CSS Font Loading (see fonts.rs): `FontFace`, `FontFaceSet` and
// `document.fonts`. Faces created by scripts are loaded here (array buffer
// sources directly, url() sources with fetch()) and registered with the
// embedder (`N.register`); faces from `@font-face` rules are loaded by the
// embedder, which reports their status through the `fontsUpdated` hook.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const state = new WeakMap();
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const fail = (msg, name) => new DOMException(msg, name);
  const S = (o) => {
    const s = state.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const deferred = () => {
    let resolve;
    let reject;
    const promise = new Promise((a, b) => {
      resolve = a;
      reject = b;
    });
    promise.catch(() => {});
    return { promise, resolve, reject };
  };
  const DESCRIPTORS = ['style', 'weight', 'stretch', 'unicodeRange', 'featureSettings', 'variationSettings', 'display', 'ascentOverride', 'descentOverride', 'lineGapOverride'];
  const DEFAULTS = { style: 'normal', weight: 'normal', stretch: 'normal', unicodeRange: 'U+0-10FFFF', featureSettings: 'normal', variationSettings: 'normal', display: 'auto', ascentOverride: 'normal', descentOverride: 'normal', lineGapOverride: 'normal' };
  const clean = (v) => String(v).replace(/[;{}]/g, '').trim();
  const unquote = (f) => {
    f = String(f).trim();
    if ((f[0] === '"' || f[0] === "'") && f[f.length - 1] === f[0]) return f.slice(1, -1);
    return f;
  };
  const toBuffer = (src) => {
    if (ArrayBuffer.isView(src)) return new Uint8Array(src.buffer, src.byteOffset, src.byteLength).slice().buffer;
    return src.slice(0);
  };
  const isBufferSource = (src) => {
    if (ArrayBuffer.isView(src)) return true;
    try {
      Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get.call(src);
      return true;
    } catch (e) {
      return false;
    }
  };

  // The sources of a `src` descriptor: `[{ local }, { url }]`, or `null`
  // when it does not parse.
  const parseSources = (text) => {
    const out = [];
    const re = /\s*(?:local\(\s*(?:"([^"]*)"|'([^']*)'|([^)]*?))\s*\)|url\(\s*(?:"([^"]*)"|'([^']*)'|([^)]*?))\s*\)(?:\s*(?:format|tech)\([^)]*\))*)\s*(,|$)/y;
    let i = 0;
    while (i < text.length) {
      re.lastIndex = i;
      const m = re.exec(text);
      if (!m || m[0].length === 0) return null;
      if (m[1] !== undefined || m[2] !== undefined || m[3] !== undefined) {
        out.push({ local: (m[1] ?? m[2] ?? m[3]).trim() });
      } else {
        out.push({ url: (m[4] ?? m[5] ?? m[6]).trim() });
      }
      i = re.lastIndex;
    }
    return out.length ? out : null;
  };

  class FontFace {
    constructor(family, source, descriptors) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'FontFace': 2 arguments required");
      const s = { family: unquote(family), status: 'unloaded', done: deferred(), source: null, buffer: null, css: false, sets: new Set() };
      for (const k of DESCRIPTORS) {
        const v = descriptors && descriptors[k] !== undefined ? clean(descriptors[k]) : DEFAULTS[k];
        s[k] = v;
      }
      state.set(this, s);
      if (source === TOKEN) {
        s.css = true;
      } else if (isBufferSource(source)) {
        s.buffer = toBuffer(source);
        // Binary sources load immediately.
        this.load();
      } else {
        s.source = String(source);
      }
    }
    get family() { return S(this).family; }
    set family(v) { S(this).family = unquote(v); }
    get status() { return S(this).status; }
    get loaded() { return S(this).done.promise; }
    load() {
      const s = S(this);
      if (s.status !== 'unloaded' || s.css) return s.done.promise;
      setStatus(this, 'loading');
      const register = (buf) => {
        const err = N.register(s.family, buf, s.weight, s.style, s.stretch, s.unicodeRange);
        if (typeof err === 'string') throw fail(err, 'SyntaxError');
        setStatus(this, 'loaded');
        s.done.resolve(this);
      };
      const failLoad = (e) => {
        setStatus(this, 'error');
        s.done.reject(e instanceof DOMException ? e : fail(String(e && e.message || e), 'NetworkError'));
      };
      if (s.buffer) {
        Promise.resolve().then(() => register(s.buffer)).catch(failLoad);
        return s.done.promise;
      }
      // `src` descriptor: `local(name)` and `url(...) format(...)` sources,
      // tried in order (as in Chrome, a missing local font or a failed
      // fetch moves on to the next; none left is a NetworkError).
      const sources = parseSources(s.source || '');
      if (!sources) {
        Promise.resolve().then(() => failLoad(fail('Failed to load the font: invalid source', 'SyntaxError')));
        return s.done.promise;
      }
      const tryFrom = (i) => {
        if (i >= sources.length) return Promise.reject(fail('A network error occurred.', 'NetworkError'));
        const src = sources[i];
        if (src.local !== undefined) {
          if (N.registerLocal(s.family, src.local)) {
            setStatus(this, 'loaded');
            s.done.resolve(this);
            return Promise.resolve();
          }
          return tryFrom(i + 1);
        }
        if (typeof G.fetch !== 'function' || !N.allowed(src.url, 'font-src')) return tryFrom(i + 1);
        return G.fetch(src.url, { mode: 'cors', credentials: 'same-origin' })
          .then((r) => {
            if (!r.ok) throw fail('The font could not be fetched (HTTP ' + r.status + ')', 'NetworkError');
            return r.arrayBuffer();
          })
          .then(register, () => tryFrom(i + 1));
      };
      Promise.resolve().then(() => tryFrom(0)).catch(failLoad);
      return s.done.promise;
    }
  }
  for (const k of DESCRIPTORS) {
    def(FontFace.prototype, k, {
      get() { return S(this)[k]; },
      set(v) { S(this)[k] = clean(v); },
    });
  }
  def(FontFace.prototype, Symbol.toStringTag, { value: 'FontFace', enumerable: false });

  function setStatus(face, status) {
    const s = state.get(face);
    s.status = status;
    for (const set of s.sets) update(set);
  }

  // ------------------------------------------------------------ FontFaceSet

  class FontFaceSet extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      super();
      state.set(this, { faces: new Set(), css: [], ready: deferred(), status: 'loaded', embedderLoading: false });
      S(this).ready.resolve(this);
    }
    get status() { return S(this).status; }
    get ready() { return S(this).ready.promise; }
    get size() { return all(this).length; }
    add(face) {
      const f = state.get(face);
      if (!f || !(face instanceof FontFace)) throw new TypeError("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'");
      if (f.css) throw fail('CSS-connected font faces cannot be added', 'InvalidModificationError');
      S(this).faces.add(face);
      f.sets.add(this);
      update(this);
      return this;
    }
    delete(face) {
      const f = state.get(face);
      if (!f || f.css) return false;
      f.sets.delete(this);
      const r = S(this).faces.delete(face);
      update(this);
      return r;
    }
    has(face) {
      return all(this).includes(face);
    }
    clear() {
      for (const f of S(this).faces) state.get(f).sets.delete(this);
      S(this).faces.clear();
      update(this);
    }
    forEach(cb, thisArg) {
      for (const f of all(this)) cb.call(thisArg, f, f, this);
    }
    entries() { return all(this).map((f) => [f, f])[Symbol.iterator](); }
    keys() { return all(this)[Symbol.iterator](); }
    values() { return all(this)[Symbol.iterator](); }
    [Symbol.iterator]() { return all(this)[Symbol.iterator](); }
    check(font, text) {
      const faces = matching(this, font, text);
      return faces.every((f) => state.get(f).status === 'loaded');
    }
    load(font, text) {
      let faces;
      try {
        faces = matching(this, font, text);
      } catch (e) {
        return Promise.reject(e);
      }
      return Promise.all(faces.map((f) => f.load()));
    }
  }
  def(FontFaceSet.prototype, Symbol.toStringTag, { value: 'FontFaceSet', enumerable: false });
  for (const name of ['onloading', 'onloadingdone', 'onloadingerror']) {
    const handlers = new WeakMap();
    def(FontFaceSet.prototype, name, {
      get() { return handlers.get(this) || null; },
      set(v) {
        const old = handlers.get(this);
        if (old) this.removeEventListener(name.slice(2), old);
        if (typeof v === 'function') {
          handlers.set(this, v);
          this.addEventListener(name.slice(2), v);
        } else {
          handlers.delete(this);
        }
      },
    });
  }

  const all = (set) => {
    const s = S(set);
    return s.css.concat(Array.from(s.faces));
  };

  // The families of a CSS `font` shorthand value (`bold 16px "A", B`).
  function families(font) {
    const str = String(font).trim();
    const m = /(?:^|\s)(?:[\d.]+(?:px|pt|em|rem|%|ex|ch|vw|vh|pc|in|cm|mm|q)|xx-small|x-small|small|medium|large|x-large|xx-large|smaller|larger)(?:\s*\/\s*\S+)?\s+(.+)$/i.exec(str);
    if (!m) throw fail("Could not parse '" + str + "' as a font", 'SyntaxError');
    return m[1].split(',').map((f) => unquote(f).toLowerCase()).filter(Boolean);
  }

  function matching(set, font, text) {
    const fams = families(font);
    const chars = text === undefined ? null : Array.from(String(text)).map((c) => c.codePointAt(0));
    return all(set).filter((f) => {
      const s = state.get(f);
      if (!fams.includes(s.family.toLowerCase())) return false;
      if (!chars || !chars.length) return true;
      const ranges = s.unicodeRange.split(',').map((r) => {
        const t = r.trim().replace(/^u\+/i, '');
        if (t.includes('?')) return [parseInt(t.replace(/\?/g, '0'), 16), parseInt(t.replace(/\?/g, 'F'), 16)];
        const [a, b] = t.split('-');
        return [parseInt(a, 16), parseInt(b === undefined ? a : b, 16)];
      });
      return chars.some((c) => ranges.some(([a, b]) => c >= a && c <= b));
    });
  }

  function update(set) {
    const s = S(set);
    const loading = s.embedderLoading || all(set).some((f) => state.get(f).status === 'loading');
    if (loading && s.status === 'loaded') {
      s.status = 'loading';
      s.ready = deferred();
      Promise.resolve().then(() => set.dispatchEvent(new Event('loading')));
    } else if (!loading && s.status === 'loading') {
      s.status = 'loaded';
      const ready = s.ready;
      Promise.resolve().then(() => {
        set.dispatchEvent(new Event('loadingdone'));
        ready.resolve(set);
      });
    }
  }

  const sets = new WeakMap();
  const fontsOf = (d) => {
    let set = sets.get(d);
    if (!set) {
      set = new FontFaceSet(TOKEN);
      sets.set(d, set);
    }
    return set;
  };
  def(Document.prototype, 'fonts', {
    get() {
      return fontsOf(this);
    },
  });

  // The embedder reports `@font-face` faces: [[family, status], ...].
  N.setHook('fontsUpdated', (list, loading) => {
    const set = fontsOf(G.document);
    const s = S(set);
    list.forEach(([family, status], i) => {
      let face = s.css[i];
      if (!face) {
        face = new FontFace(family, TOKEN);
        state.get(face).sets.add(set);
        s.css.push(face);
      }
      const f = state.get(face);
      if (f.status !== status) {
        f.status = status;
        if (status === 'loaded') f.done.resolve(face);
        if (status === 'error') f.done.reject(fail('A network error occurred.', 'NetworkError'));
      }
    });
    s.embedderLoading = !!loading;
    update(set);
  });

  global('FontFace', FontFace);
  global('FontFaceSet', FontFaceSet);
})
