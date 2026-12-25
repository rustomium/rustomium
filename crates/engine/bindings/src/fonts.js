// CSS Font Loading (see fonts.rs): `FontFace`, `FontFaceSet` and
// `document.fonts`. Faces created by scripts are loaded here (array buffer
// sources directly, url() sources with fetch()) and registered with the
// embedder (`N.addFace`); faces from `@font-face` rules are loaded by the
// embedder, which reports their status through the `fontsUpdated` hook.
// A script's face is used for text while it is in `document.fonts`.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const state = new WeakMap();
  const { def } = N.shared;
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
  // [attribute, descriptor, initial value].
  const DESCRIPTORS = [['style', 'font-style', 'normal'], ['weight', 'font-weight', 'normal'],
    ['stretch', 'font-stretch', 'normal'], ['width', 'font-stretch', 'normal'],
    ['unicodeRange', 'unicode-range', 'U+0-10FFFF'], ['featureSettings', 'font-feature-settings', 'normal'],
    ['variationSettings', 'font-variation-settings', 'normal'], ['display', 'font-display', 'auto'],
    ['ascentOverride', 'ascent-override', 'normal'], ['descentOverride', 'descent-override', 'normal'],
    ['lineGapOverride', 'line-gap-override', 'normal']];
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

  // The faces by the number the embedder knows the waiting ones by.
  const waiting = new Map();
  let lastFace = 0;

  class FontFace {
    constructor(family, source, descriptors = undefined) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'FontFace': 2 arguments required");
      const s = { name: '', status: 'unloaded', done: deferred(), sources: null, buffer: null, css: null,
        font: null, face: 0, number: 0, sets: new Set(), values: new Map() };
      if (source === TOKEN) {
        state.set(this, s);
        return;
      }
      if (descriptors !== undefined && descriptors !== null && typeof descriptors !== 'object' && typeof descriptors !== 'function') {
        throw new TypeError("Failed to construct 'FontFace': The provided value is not of type 'FontFaceDescriptors'.");
      }
      s.name = familyName(family);
      let error = null;
      if (isBufferSource(source)) {
        s.buffer = toBuffer(source);
      } else {
        const text = String(source);
        const src = N.descriptor('src', text);
        s.sources = src && parseSources(src);
        if (!s.sources) error = fail(`Failed to construct 'FontFace': '${text}' is not a valid source.`, 'SyntaxError');
      }
      // (`width` is the name of `stretch` in CSS Fonts 4, and wins.)
      for (const [attribute, name] of DESCRIPTORS) {
        const given = descriptors ? descriptors[attribute] : undefined;
        if (given === undefined) continue;
        const v = N.descriptor(name, String(given));
        if (v === null) error = error || fail(`Failed to construct 'FontFace': '${given}' is not a valid ${attribute}.`, 'SyntaxError');
        else s.values.set(name, v);
      }
      state.set(this, s);
      if (error) {
        s.status = 'error';
        s.done.reject(error);
      } else if (s.buffer) {
        // Binary sources load immediately.
        load(this, s);
      }
    }
    get family() { return N.family(S(this).name); }
    set family(v) {
      const s = S(this);
      s.name = familyName(v);
      describe(s);
    }
    get status() { return S(this).status; }
    get loaded() { return S(this).done.promise; }
    load() {
      try {
        return load(this, S(this));
      } catch (e) {
        return Promise.reject(e);
      }
    }
  }
  const load = (face, s) => {
    if (s.status !== 'unloaded') return s.done.promise;
    if (s.css && N.loadCss(s.css.key)) {
      // (The embedder tells when it is loaded.)
      setStatus(face, 'loading');
      return s.done.promise;
    }
    setStatus(face, 'loading');
    describe(s);
    const finish = (font) => {
      s.font = font;
      s.buffer = null;
      describe(s);
      setStatus(face, 'loaded');
      s.done.resolve(face);
    };
    const register = (buf) => {
      const font = N.decode(buf);
      if (typeof font === 'string') throw fail(font, 'SyntaxError');
      finish(font);
    };
    const failLoad = (e) => {
      setStatus(face, 'error');
      s.done.reject(e instanceof DOMException ? e : fail(String(e && e.message || e), 'NetworkError'));
    };
    if (s.buffer) {
      Promise.resolve().then(() => register(s.buffer)).catch(failLoad);
      return s.done.promise;
    }
    // `src` descriptor: `local(name)` and `url(...) format(...)` sources,
    // tried in order (as in Chrome, a missing local font or a failed
    // fetch moves on to the next; none left is a NetworkError).
    const { sources } = s;
    const tryFrom = (i) => {
      if (i >= sources.length) return Promise.reject(fail('A network error occurred.', 'NetworkError'));
      const src = sources[i];
      if (src.local !== undefined) {
        const font = N.loadLocal(src.local);
        if (font === null) return tryFrom(i + 1);
        finish(font);
        return Promise.resolve();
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
  };
  // A quoted family is the string; anything else is taken as it is (and
  // serialized as a string when it is not a sequence of identifiers).
  const familyName = (v) => {
    const text = String(v);
    const quoted = N.unquote(text);
    return quoted === null ? text : quoted;
  };
  const value = (s, name) => {
    const v = s.values.get(name);
    if (v !== undefined) return v;
    return DESCRIPTORS.find((d) => d[1] === name)[2];
  };
  // Tells the embedder what the descriptors of a script's face in
  // `document.fonts` select: the font once it is loaded; before, what text
  // makes it load.
  const describe = (s) => {
    if (s.face) {
      N.removeFace(s.face);
      s.face = 0;
    }
    const args = () => [s.name, value(s, 'font-weight'), value(s, 'font-style'), value(s, 'font-stretch'), value(s, 'unicode-range'),
      value(s, 'font-feature-settings'), value(s, 'font-variation-settings')];
    if (s.number) {
      N.unwatch(s.number);
      waiting.delete(s.number);
      s.number = 0;
    }
    if (!s.sets.size || (s.css && !s.font)) return;
    if (s.font) {
      s.face = N.addFace(s.font, ...args());
    } else if (s.status === 'unloaded' && s.name !== '') {
      s.number = ++lastFace;
      waiting.set(s.number, s);
      N.watch(s.number, ...args());
    }
  };
  for (const [attribute, name] of DESCRIPTORS) {
    const d = Object.getOwnPropertyDescriptor({
      get [attribute]() { return value(S(this), name); },
      set [attribute](v) {
        const s = S(this);
        const text = String(v);
        const parsed = N.descriptor(name, text);
        if (parsed === null) throw fail(`Failed to set the '${attribute}' property on 'FontFace': '${text}' is not valid.`, 'SyntaxError');
        s.values.set(name, parsed);
        describe(s);
      },
    }, attribute);
    def(FontFace.prototype, attribute, { get: d.get, set: d.set });
  }
  def(FontFace.prototype, Symbol.toStringTag, { value: 'FontFace', enumerable: false });

  function setStatus(face, status) {
    const s = state.get(face);
    s.status = status;
    for (const set of s.sets) {
      const t = state.get(set);
      if (status === 'loaded') t.done.push(face);
      if (status === 'error') t.failed.push(face);
      update(set);
    }
  }

  const loadEvents = new WeakMap();
  class FontFaceSetLoadEvent extends Event {
    constructor(type, eventInitDict = undefined) {
      super(type, eventInitDict);
      const faces = eventInitDict && eventInitDict.fontfaces !== undefined ? [...eventInitDict.fontfaces] : [];
      for (const f of faces) {
        if (!state.has(f) || !(f instanceof FontFace)) throw new TypeError("Failed to construct 'FontFaceSetLoadEvent': Failed to convert value to 'FontFace'.");
      }
      loadEvents.set(this, Object.freeze(faces));
    }
    get fontfaces() {
      const f = loadEvents.get(this);
      if (!f) throw new TypeError('Illegal invocation');
      return f;
    }
  }
  def(FontFaceSetLoadEvent.prototype, Symbol.toStringTag, { value: 'FontFaceSetLoadEvent', enumerable: false });

  // ------------------------------------------------------------ FontFaceSet

  class FontFaceSet extends EventTarget {
    constructor(token = null, document) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      super();
      // "Pending on the environment": `ready` waits for a document that is
      // still loading, whose text may need fonts nobody asked for yet.
      const waits = !N.shared.worker && document === G.document && document.readyState !== 'complete';
      const s = { faces: new Set(), css: new Map(), ready: deferred(), waits, status: 'loaded', embedderLoading: false, done: [], failed: [] };
      state.set(this, s);
      if (!waits) {
        settled(s, this);
        return;
      }
      G.addEventListener('load', () => G.setTimeout(() => {
        s.waits = false;
        if (s.status === 'loaded') settled(s, this);
      }, 0), { once: true });
    }
    get status() { return S(this).status; }
    get ready() { return S(this).ready.promise; }
    get size() { return all(this).length; }
    add(font) {
      const s = S(this);
      const f = state.get(font);
      if (!f || !(font instanceof FontFace)) throw new TypeError("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'");
      if (f.css) throw fail('CSS-connected font faces cannot be added', 'InvalidModificationError');
      if (s.faces.has(font)) return this;
      s.faces.add(font);
      f.sets.add(this);
      describe(f);
      update(this);
      return this;
    }
    delete(font) {
      const s = S(this);
      const f = state.get(font);
      if (!f || !(font instanceof FontFace)) throw new TypeError("Failed to execute 'delete' on 'FontFaceSet': parameter 1 is not of type 'FontFace'");
      if (f.css || !s.faces.delete(font)) return false;
      f.sets.delete(this);
      describe(f);
      update(this);
      return true;
    }
    has(font) {
      if (!state.has(font) || !(font instanceof FontFace)) throw new TypeError("Failed to execute 'has' on 'FontFaceSet': parameter 1 is not of type 'FontFace'");
      return all(this).includes(font);
    }
    clear() {
      const { faces } = S(this);
      const gone = [...faces];
      faces.clear();
      for (const f of gone) {
        state.get(f).sets.delete(this);
        describe(state.get(f));
      }
      update(this);
    }
    forEach(callback, thisArg = undefined) {
      const cb = callback;
      if (typeof cb !== 'function') throw new TypeError("Failed to execute 'forEach' on 'FontFaceSet': parameter 1 is not of type 'Function'.");
      for (const f of all(this)) cb.call(thisArg, f, f, this);
    }
    entries() { return all(this).map((f) => [f, f])[Symbol.iterator](); }
    keys() { return all(this)[Symbol.iterator](); }
    values() { return all(this)[Symbol.iterator](); }
    [Symbol.iterator]() { return all(this)[Symbol.iterator](); }
    check(font, text = ' ') {
      S(this);
      if (arguments.length === 0) throw new TypeError("Failed to execute 'check' on 'FontFaceSet': 1 argument required, but only 0 present.");
      const faces = matching(this, font, text);
      return faces.every((f) => state.get(f).status === 'loaded');
    }
    load(font, text = ' ') {
      let faces;
      try {
        S(this);
        if (arguments.length === 0) throw new TypeError("Failed to execute 'load' on 'FontFaceSet': 1 argument required, but only 0 present.");
        faces = matching(this, font, text);
      } catch (e) {
        return Promise.reject(e);
      }
      return Promise.all(faces.map((f) => load(f, state.get(f))));
    }
  }
  def(FontFaceSet.prototype, Symbol.toStringTag, { value: 'FontFaceSet', enumerable: false });
  for (const name of ['onloading', 'onloadingdone', 'onloadingerror']) {
    const handlers = new WeakMap();
    const d = Object.getOwnPropertyDescriptor({
      get [name]() { S(this); return handlers.get(this) || null; },
      set [name](v) {
        S(this);
        const old = handlers.get(this);
        if (old) this.removeEventListener(name.slice(2), old);
        if (typeof v === 'function') {
          handlers.set(this, v);
          this.addEventListener(name.slice(2), v);
        } else {
          handlers.delete(this);
        }
      },
    }, name);
    def(FontFaceSet.prototype, name, { get: d.get, set: d.set });
  }

  // The faces of a set: those of the `@font-face` rules in order (one
  // object per rule for as long as it is there), then the scripts'.
  const all = (set) => {
    const s = S(set);
    const rules = N.cssFaces();
    const old = s.css;
    if (rules.length || old.size) {
      const now = new Map();
      const css = [];
      const status = embedder.get(set);
      for (const [key, family, sources, ...values] of rules) {
        const known = old.get(key);
        let face = known && known.shift();
        if (!face) {
          face = new FontFace('', TOKEN);
          const f = state.get(face);
          f.name = family;
          f.sources = sources.map(([local, text]) => (local ? { local: text } : { url: text }));
          f.css = { key };
          values.forEach((v, i) => { if (v !== null) f.values.set(CSS_VALUES[i], v); });
          f.sets.add(set);
          const st = status && status.get(key);
          if (st) settle(face, st);
        }
        css.push(face);
        if (now.has(key)) now.get(key).push(face);
        else now.set(key, [face]);
      }
      // The faces of rules that are gone are not CSS-connected any more.
      for (const gone of old.values()) {
        for (const face of gone) {
          const f = state.get(face);
          f.css = null;
          f.sets.delete(set);
          describe(f);
        }
      }
      s.css = now;
      return css.concat(Array.from(s.faces));
    }
    return Array.from(s.faces);
  };
  const CSS_VALUES = ['font-style', 'font-weight', 'font-stretch', 'unicode-range', 'font-feature-settings',
    'font-variation-settings', 'font-display', 'ascent-override', 'descent-override', 'line-gap-override'];
  // What the embedder said about the `@font-face` rules: set -> Map(key -> status).
  const embedder = new WeakMap();
  const settle = (face, status) => {
    const f = state.get(face);
    if (f.status === status || (f.status === 'loading' && status === 'unloaded')) return;
    f.status = status;
    if (status === 'loaded') f.done.resolve(face);
    if (status === 'error') f.done.reject(fail('A network error occurred.', 'NetworkError'));
  };

  // The faces that show `text` in the font of a CSS `font` value: per
  // family, those with the nearest width, style and weight (CSS Fonts 4
  // §5.2) whose `unicode-range` has a character of it.
  const WIDTHS = { 'ultra-condensed': 50, 'extra-condensed': 62.5, condensed: 75, 'semi-condensed': 87.5, normal: 100,
    'semi-expanded': 112.5, expanded: 125, 'extra-expanded': 150, 'ultra-expanded': 200, auto: 100 };
  const range = (text, words) => {
    const v = text.split(' ').map((w) => (words[w] !== undefined ? words[w] : parseFloat(w)));
    const b = v.length > 1 ? v[1] : v[0];
    return v[0] <= b ? [v[0], b] : [b, v[0]];
  };
  const nearest = (faces, get, want, below) => {
    // `below(v)`: whether values under `want` are looked at first.
    let best = null;
    for (const f of faces) {
      const [a, b] = get(f);
      const rank = a <= want && want <= b ? [0, 0] : below(a, b);
      if (!best || rank[0] < best.rank[0] || (rank[0] === best.rank[0] && rank[1] < best.rank[1])) best = { rank, faces: [f] };
      else if (rank[0] === best.rank[0] && rank[1] === best.rank[1]) best.faces.push(f);
    }
    return best ? best.faces : [];
  };
  function matching(set, font, text) {
    const parsed = N.parseFont(String(font));
    if (parsed === null) throw fail("Could not parse '" + font + "' as a font", 'SyntaxError');
    const [weight, style, width, ...families] = parsed;
    const chars = Array.from(String(text), (c) => c.codePointAt(0));
    const every = all(set);
    const out = new Set();
    for (const family of families) {
      const name = family.toLowerCase();
      let faces = every.filter((f) => state.get(f).name.trim().toLowerCase() === name);
      if (!faces.length) continue;
      faces = nearest(faces, (f) => range(value(state.get(f), 'font-stretch'), WIDTHS), width, (a, b) => {
        const under = b < width;
        return [under === (width <= 100) ? 1 : 2, under ? width - b : a - width];
      });
      const order = style === 0 ? ['normal', 'oblique', 'italic'] : style === 1 ? ['italic', 'oblique', 'normal'] : ['oblique', 'italic', 'normal'];
      const rank = (f) => Math.max(0, order.indexOf(value(state.get(f), 'font-style').split(' ')[0]));
      const first = Math.min(...faces.map(rank));
      faces = faces.filter((f) => rank(f) === first);
      faces = nearest(faces, (f) => range(value(state.get(f), 'font-weight'), { normal: 400, bold: 700, auto: 400 }), weight, (a, b) => {
        const under = b < weight;
        const d = under ? weight - b : a - weight;
        if (weight >= 400 && weight <= 500) return [!under && a <= 500 ? 1 : under ? 2 : 3, d];
        return [under === (weight < 400) ? 1 : 2, d];
      });
      for (const f of faces) {
        const ranges = value(state.get(f), 'unicode-range').split(',').map((r) => {
          const [a, b] = r.trim().slice(2).split('-');
          return [parseInt(a, 16), parseInt(b === undefined ? a : b, 16)];
        });
        if (chars.some((c) => ranges.some(([a, b]) => c >= a && c <= b))) out.add(f);
      }
    }
    return [...out];
  }

  function settled(s, set) {
    s.ready.settled = true;
    s.ready.resolve(set);
  }
  function update(set) {
    const s = S(set);
    const busy = (f) => state.get(f).status === 'loading';
    const loading = s.embedderLoading || [...s.faces].some(busy) || [...s.css.values()].some((l) => l.some(busy));
    if (loading && s.status === 'loaded') {
      s.status = 'loading';
      if (s.ready.settled) s.ready = deferred();
      Promise.resolve().then(() => set.dispatchEvent(new FontFaceSetLoadEvent('loading')));
    } else if (!loading && s.status === 'loading') {
      s.status = 'loaded';
      Promise.resolve().then(() => {
        const { done, failed } = s;
        s.done = [];
        s.failed = [];
        set.dispatchEvent(new FontFaceSetLoadEvent('loadingdone', { fontfaces: done }));
        if (failed.length) set.dispatchEvent(new FontFaceSetLoadEvent('loadingerror', { fontfaces: failed }));
        if (!s.waits && s.status === 'loaded') settled(s, set);
      });
    }
  }

  const sets = new WeakMap();
  const fontsOf = (d) => {
    let set = sets.get(d);
    if (!set) {
      set = new FontFaceSet(TOKEN, d);
      sets.set(d, set);
    }
    return set;
  };
  def(Document.prototype, 'fonts', Object.getOwnPropertyDescriptor({
    get fonts() {
      return fontsOf(this);
    },
  }, 'fonts'));

  // The embedder reports the `@font-face` rules: [[key, status], ...].
  N.setHook('fontsUpdated', (list, loading) => {
    const set = fontsOf(G.document);
    const s = S(set);
    const status = new Map(list);
    embedder.set(set, status);
    for (const [key, faces] of s.css) {
      const st = status.get(key);
      if (!st) continue;
      for (const face of faces) {
        const before = state.get(face).status;
        settle(face, st);
        if (before === state.get(face).status) continue;
        if (st === 'loaded') s.done.push(face);
        if (st === 'error') s.failed.push(face);
      }
    }
    s.embedderLoading = !!loading;
    update(set);
  });
  // Text needs a script's face that is not loaded.
  N.setHook('fontWanted', (number) => {
    const s = waiting.get(number);
    if (!s) return;
    for (const set of s.sets) {
      for (const face of S(set).faces) if (state.get(face) === s) load(face, s);
    }
  });

  global('FontFace', FontFace);
  global('FontFaceSet', FontFaceSet);
  global('FontFaceSetLoadEvent', FontFaceSetLoadEvent);
})
