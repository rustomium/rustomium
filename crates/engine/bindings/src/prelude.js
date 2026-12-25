// The script-facing part of the embedder services (see view.rs): CSSOM View
// (geometry, scrolling, getComputedStyle, matchMedia), element.style,
// fetch()/Headers/Request/Response, XMLHttpRequest, URL/URLSearchParams,
// TextEncoder/TextDecoder, history, focus, input event dispatch and a few
// small Web APIs. It runs once per window realm and receives the native
// helpers as `N`; nothing here is reachable by pages except the APIs it
// defines.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const hidden = new WeakMap();
  const { def } = N.shared;
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const replaceable = (name, get) =>
    def(G, name, {
      get,
      set(v) {
        Object.defineProperty(G, name, { value: v, writable: true, configurable: true, enumerable: true });
      },
    });
  const trusted = (e) => {
    N.trusted(e);
    return e;
  };
  const domError = (msg, name) => new DOMException(msg, name);
  const doc = () => G.document;
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };

  // ------------------------------------------------------------ geometry

  const rectInit = (o) => {
    if (o === null) o = {};
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError("The provided value is not of type 'DOMRectInit'.");
    // (Read in lexicographical order, as Web IDL asks.)
    const { height = 0, width = 0, x = 0, y = 0 } = o;
    return [x, y, width, height];
  };
  class DOMRectReadOnly {
    constructor(x = 0, y = 0, width = 0, height = 0) {
      hidden.set(this, [+x, +y, +width, +height]);
    }
    static fromRect(other = {}) { return new DOMRectReadOnly(...rectInit(other)); }
    get x() { return hidden.get(this)[0]; }
    get y() { return hidden.get(this)[1]; }
    get width() { return hidden.get(this)[2]; }
    get height() { return hidden.get(this)[3]; }
    get top() { const r = hidden.get(this); return Math.min(r[1], r[1] + r[3]); }
    get right() { const r = hidden.get(this); return Math.max(r[0], r[0] + r[2]); }
    get bottom() { const r = hidden.get(this); return Math.max(r[1], r[1] + r[3]); }
    get left() { const r = hidden.get(this); return Math.min(r[0], r[0] + r[2]); }
    toJSON() {
      if (!hidden.has(this)) throw new TypeError('Illegal invocation');
      const { x, y, width, height, top, right, bottom, left } = this;
      return { x, y, width, height, top, right, bottom, left };
    }
  }
  class DOMRect extends DOMRectReadOnly {
    // (Written out: the implicit one goes through an array.)
    constructor(x = 0, y = 0, width = 0, height = 0) { super(x, y, width, height); }
    static fromRect(other = {}) { return new DOMRect(...rectInit(other)); }
    get x() { return hidden.get(this)[0]; }
    set x(v) { hidden.get(this)[0] = +v; }
    get y() { return hidden.get(this)[1]; }
    set y(v) { hidden.get(this)[1] = +v; }
    get width() { return hidden.get(this)[2]; }
    set width(v) { hidden.get(this)[2] = +v; }
    get height() { return hidden.get(this)[3]; }
    set height(v) { hidden.get(this)[3] = +v; }
  }
  class DOMRectList {
    constructor(token = null, rects) {
      if (token !== TOKEN) illegal();
      hidden.set(this, rects);
      rects.forEach((r, i) => Object.defineProperty(this, i, { value: r, enumerable: true, configurable: true }));
    }
    get length() { return hidden.get(this).length; }
    item(index) {
      const rects = hidden.get(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'item' on 'DOMRectList': 1 argument required, but only 0 present.");
      const r = rects[index >>> 0];
      return r === undefined ? null : r;
    }
    [Symbol.iterator]() { return hidden.get(this)[Symbol.iterator](); }
  }
  N.shared.rectList = (rects) => new DOMRectList(TOKEN, rects);
  // `new DOMRect(x, y, width, height)` of four numbers.
  const { create } = Object;
  const DRP = DOMRect.prototype;
  const newRect = (x, y, width, height) => {
    const r = create(DRP);
    hidden.set(r, [x, y, width, height]);
    return r;
  };
  // What the other preludes do with the interfaces of the Geometry module
  // (geometry.js adds the points, matrices and quads when it is loaded):
  // the structured-clone steps ([interface name, numbers…] and back), and
  // rectangles kept in an object that reflects something else.
  N.shared.geometry = {
    others: null,
    make: null,
    serialize(v, here = false) {
      const r = hidden.get(v);
      if (r === undefined || r.length !== 4 || !(v instanceof DOMRectReadOnly)) {
        const own = this.others && this.others(v);
        if (own || here) return own;
        // (An object of another window: its own preludes know it.)
        const other = N.shared.realmOf(v);
        return other && other.geometry ? other.geometry.serialize(v, true) : null;
      }
      return [v instanceof DOMRect ? 'DOMRect' : 'DOMRectReadOnly', r[0], r[1], r[2], r[3]];
    },
    deserialize(name, n) {
      if (name === 'DOMRect') return newRect(n[0], n[1], n[2], n[3]);
      if (name === 'DOMRectReadOnly') return new DOMRectReadOnly(n[0], n[1], n[2], n[3]);
      if (!this.make) void G.DOMPoint; // Loads geometry.js.
      return this.make && this.make(name, n);
    },
    // A DOMRect whose x, y, width and height are elements 0 to 3 of `v`.
    rect(v) { const r = create(DRP); hidden.set(r, v); return r; },
  };
  global('DOMRectReadOnly', DOMRectReadOnly);
  global('DOMRect', DOMRect);
  if (G.SVGElement) global('SVGRect', DOMRect);
  global('DOMRectList', DOMRectList);

  const scroll = () => N.scroll();
  const isRoot = (el) => el === el.ownerDocument.documentElement;
  const isQuirksBody = (el) =>
    el.ownerDocument.compatMode === 'BackCompat' && el === el.ownerDocument.body;
  const scrollingRoot = (el) => isRoot(el) || isQuirksBody(el);

  function union(boxes) {
    let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
    for (const b of boxes) {
      x0 = Math.min(x0, b[0]);
      y0 = Math.min(y0, b[1]);
      x1 = Math.max(x1, b[0] + b[2]);
      y1 = Math.max(y1, b[1] + b[3]);
    }
    return [x0, y0, x1 - x0, y1 - y0];
  }

  // Boxes are in document coordinates, fixed ones included (at the
  // document scroll offset).
  const clientOffset = () => scroll();

  // `N.geometry(el, query, name)` answers one of these from the layout
  // (see `GeometryQuery` in view.rs): only what the attribute needs is
  // computed and copied here.
  const G_BOUNDS = 0, G_BORDER = 1, G_CLIENT = 2, G_SCROLL_SIZE = 3, G_SCROLL_POS = 4,
    G_OFFSET = 5, G_ORIGIN = 6;

  const EP = Element.prototype;
  const HP = HTMLElement.prototype;
  method(EP, 'getBoundingClientRect', function getBoundingClientRect() {
    const u = N.geometry(this, G_BOUNDS, 'getBoundingClientRect');
    if (!u) return newRect(0, 0, 0, 0);
    const s = clientOffset();
    return newRect(u[0] - s[0], u[1] - s[1], u[2], u[3]);
  });
  method(EP, 'getClientRects', function getClientRects() {
    const m = N.metrics(this, 'getClientRects');
    if (!m) return new DOMRectList(TOKEN, []);
    const [sx, sy] = clientOffset();
    return new DOMRectList(TOKEN, m.clientBoxes.map((b) => newRect(b[0] - sx, b[1] - sy, b[2], b[3])));
  });
  if (G.Text) {
    // Range-less fallback used by some libraries.
    method(Text.prototype, 'getBoundingClientRect', EP.getBoundingClientRect);
  }

  // `g`: the G_OFFSET answer `[x, y, fixed, offsetParent]` (the origin of
  // the first border box), or null for an element without boxes.
  function offsetParentOf(el, g) {
    if (!g || g[2]) return null;
    const body = el.ownerDocument.body;
    if (el === body || isRoot(el)) return null;
    return g[3];
  }
  function offsetOrigin(el, g) {
    const p = offsetParentOf(el, g);
    // Fixed boxes placed in the viewport: relative to it.
    if (!p && g && g[2]) return scroll();
    if (!p || p === el.ownerDocument.body) return [0, 0];
    return N.geometry(p, G_ORIGIN, 'offsetTop/offsetLeft') || [0, 0];
  }
  // The document coordinates of an element's first border box, transforms
  // aside.
  N.shared.origin = (el) => N.geometry(el, G_OFFSET, 'x/y');
  getter(HP, 'offsetParent', function () {
    return offsetParentOf(this, N.geometry(this, G_OFFSET, 'offsetParent'));
  });
  getter(HP, 'offsetTop', function () {
    const g = N.geometry(this, G_OFFSET, 'offsetTop');
    if (!g) return 0;
    return Math.round((g[1] - offsetOrigin(this, g)[1]) / (g[4] || 1));
  });
  getter(HP, 'offsetLeft', function () {
    const g = N.geometry(this, G_OFFSET, 'offsetLeft');
    if (!g) return 0;
    return Math.round((g[0] - offsetOrigin(this, g)[0]) / (g[4] || 1));
  });
  getter(HP, 'offsetWidth', function () {
    const u = N.geometry(this, G_BORDER, 'offsetWidth');
    return u ? Math.round(u[2]) : 0;
  });
  getter(HP, 'offsetHeight', function () {
    const u = N.geometry(this, G_BORDER, 'offsetHeight');
    return u ? Math.round(u[3]) : 0;
  });
  // Inline boxes have no client area (no answer).
  getter(EP, 'clientTop', function () {
    const c = N.geometry(this, G_CLIENT, 'clientTop');
    return c ? Math.round(c[0]) : 0;
  });
  getter(EP, 'clientLeft', function () {
    const c = N.geometry(this, G_CLIENT, 'clientLeft');
    return c ? Math.round(c[1]) : 0;
  });
  getter(EP, 'clientWidth', function () {
    if (scrollingRoot(this)) return Math.floor(N.viewport()[0]);
    const c = N.geometry(this, G_CLIENT, 'clientWidth');
    return c ? Math.floor(c[2]) : 0;
  });
  getter(EP, 'clientHeight', function () {
    if (scrollingRoot(this)) return Math.floor(N.viewport()[1]);
    const c = N.geometry(this, G_CLIENT, 'clientHeight');
    return c ? Math.floor(c[3]) : 0;
  });
  getter(EP, 'scrollWidth', function () {
    if (scrollingRoot(this)) return Math.round(N.docSize('scrollWidth')[0]);
    const s = N.geometry(this, G_SCROLL_SIZE, 'scrollWidth');
    return s ? Math.round(s[0]) : 0;
  });
  getter(EP, 'scrollHeight', function () {
    if (scrollingRoot(this)) return Math.round(N.docSize('scrollHeight')[1]);
    const s = N.geometry(this, G_SCROLL_SIZE, 'scrollHeight');
    return s ? Math.round(s[1]) : 0;
  });
  // Scroll containers (overflow other than visible/clip) scroll their
  // contents; other elements stay at 0.
  function elementScroll(el) {
    return N.geometry(el, G_SCROLL_POS, 'scrollTop/scrollLeft') || [0, 0];
  }
  // ----- Script scrolls (CSSOM View "perform a scroll"): snapping (the
  // host snaps to the snap positions of CSS Scroll Snap), smooth scrolls
  // run over animation frames, and the `scroll` / `scrollend` events. A
  // scrolling box is an element or `null` (the viewport).
  const SNAP_NONE = 0, SNAP_END = 1, SNAP_DIR = 2;
  const nativeFrame = G.requestAnimationFrame;
  const frame = (f) => (nativeFrame || G.requestAnimationFrame).call(G, f);
  const boxOf = (el) => (scrollingRoot(el) ? null : el);
  const scrollPos = (box) => (box === null ? scroll() : elementScroll(box));
  // Boxes scrolled since the last frame, and those whose scroll ended.
  const scrolledBoxes = new Set();
  const endedBoxes = new Set();
  // Running smooth scrolls by box.
  const smoothScrolls = new Map();
  let scrollEventsQueued = false;
  function fireScrollEvent(box, type) {
    if (box === null) {
      const d = doc();
      if (d) N.dispatch(d, trusted(new Event(type, { bubbles: true })));
    } else if (box.isConnected) {
      N.dispatch(box, trusted(new Event(type)));
    }
  }
  // Fires the events of the boxes scrolled so far ("run the scroll steps").
  function flushScrollEvents() {
    const scrolled = [...scrolledBoxes];
    scrolledBoxes.clear();
    for (const b of scrolled) fireScrollEvent(b, 'scroll');
    const ended = [...endedBoxes].filter((b) => !smoothScrolls.has(b));
    for (const b of ended) {
      endedBoxes.delete(b);
      fireScrollEvent(b, 'scrollend');
    }
  }
  function queueScrollEvents() {
    if (scrollEventsQueued) return;
    scrollEventsQueued = true;
    frame(() => {
      scrollEventsQueued = false;
      flushScrollEvents();
    });
  }
  // Moves `box` to (x, y) now; whether it moved.
  function setScrollPos(box, x, y, snap) {
    const before = scrollPos(box);
    if (box === null) N.scrollTo(x, y, snap);
    else N.scrollElement(box, x, y, snap);
    const after = scrollPos(box);
    if (after[0] === before[0] && after[1] === before[1]) return false;
    scrolledBoxes.add(box);
    return true;
  }
  // `scroll-behavior` of the box (the root element's for the viewport).
  function smoothBox(box, behavior) {
    if (behavior === 'smooth') return true;
    if (behavior === 'instant') return false;
    const el = box === null ? (doc() && doc().documentElement) : box;
    const s = el && N.scrollStyle(el);
    return !!(s && s[8]);
  }
  const easeInOut = (t) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);
  function smoothStep(box, anim, now) {
    if (smoothScrolls.get(box) !== anim) return;
    if (box !== null && !box.isConnected) {
      smoothScrolls.delete(box);
      return;
    }
    if (anim.start === null) anim.start = now;
    const t = Math.min(1, Math.max(0, (now - anim.start) / anim.duration));
    const e = t >= 1 ? 1 : easeInOut(t);
    const x = anim.from[0] + (anim.to[0] - anim.from[0]) * e;
    const y = anim.from[1] + (anim.to[1] - anim.from[1]) * e;
    setScrollPos(box, x, y, SNAP_NONE);
    if (t >= 1) {
      smoothScrolls.delete(box);
      endedBoxes.add(box);
    } else {
      frame((n) => smoothStep(box, anim, n));
    }
    flushScrollEvents();
  }
  // "Perform a scroll" of `box` to (x, y): instantly or smoothly
  // (`behavior`: 'auto' follows the box's `scroll-behavior`), snapped as
  // `snap` says. A new scroll of the box ends a running smooth one.
  function performScroll(box, x, y, behavior, snap) {
    x = +x; y = +y;
    if (!Number.isFinite(x)) x = 0;
    if (!Number.isFinite(y)) y = 0;
    const running = smoothScrolls.get(box);
    if (smoothBox(box, behavior)) {
      const to = N.snapPosition(box, x, y, snap);
      // A smooth scroll to where one is going changes nothing.
      if (running && running.to[0] === to[0] && running.to[1] === to[1]) return;
      smoothScrolls.delete(box);
      const from = scrollPos(box);
      if (to[0] === from[0] && to[1] === from[1]) {
        if (running) {
          endedBoxes.add(box);
          queueScrollEvents();
        }
        return;
      }
      const dist = Math.hypot(to[0] - from[0], to[1] - from[1]);
      const anim = { from, to, start: null, duration: Math.min(450, 150 + dist / 8) };
      smoothScrolls.set(box, anim);
      frame((n) => smoothStep(box, anim, n));
      return;
    }
    smoothScrolls.delete(box);
    if (setScrollPos(box, x, y, snap) || running) {
      endedBoxes.add(box);
      queueScrollEvents();
    }
  }
  getter(EP, 'scrollTop', function () {
    return scrollingRoot(this) ? scroll()[1] : elementScroll(this)[1];
  }, function (v) {
    const box = boxOf(this);
    performScroll(box, scrollPos(box)[0], +v || 0, 'auto', SNAP_END);
  });
  getter(EP, 'scrollLeft', function () {
    return scrollingRoot(this) ? scroll()[0] : elementScroll(this)[0];
  }, function (v) {
    const box = boxOf(this);
    performScroll(box, +v || 0, scrollPos(box)[1], 'auto', SNAP_END);
  });

  // `[x, y, behavior]` of scroll(To|By) arguments: an options dictionary
  // or two coordinates (the missing ones from `base`).
  function scrollArgs(args, base) {
    let [x, y] = base;
    if (args.length >= 2) return [+args[0] || 0, +args[1] || 0, 'auto'];
    const o = args[0];
    if (o !== undefined && o !== null && typeof o !== 'object' && typeof o !== 'function') {
      throw new TypeError("The provided value is not of type 'ScrollToOptions'.");
    }
    let behavior = 'auto';
    if (o) {
      if (o.left !== undefined) x = +o.left || 0;
      if (o.top !== undefined) y = +o.top || 0;
      if (o.behavior !== undefined) {
        behavior = String(o.behavior);
        if (behavior !== 'auto' && behavior !== 'instant' && behavior !== 'smooth') {
          throw new TypeError(`The provided value '${behavior}' is not a valid enum value of type ScrollBehavior.`);
        }
      }
    }
    return [x, y, behavior];
  }
  function boxScrollTo(box, args) {
    const [x, y, behavior] = scrollArgs(args, scrollPos(box));
    performScroll(box, x, y, behavior, SNAP_END);
  }
  function boxScrollBy(box, args) {
    const [dx, dy, behavior] = scrollArgs(args, [0, 0]);
    const [x, y] = scrollPos(box);
    performScroll(box, x + dx, y + dy, behavior, SNAP_DIR);
  }
  function windowScrollTo(...args) { boxScrollTo(null, args); }
  function windowScrollBy(...args) { boxScrollBy(null, args); }
  for (const name of ['scrollTo', 'scroll']) {
    method(EP, name, function (...args) { boxScrollTo(boxOf(this), args); });
  }
  method(EP, 'scrollBy', function (...args) { boxScrollBy(boxOf(this), args); });

  // The position along one axis that brings [a0, a1] into the port
  // [p0, p1] as `align` says (CSSOM View "scroll a target into view"),
  // from scroll position `cur`.
  function alignAxis(cur, a0, a1, p0, p1, align) {
    const size = a1 - a0, port = p1 - p0;
    if (align === 'start') return cur + a0 - p0;
    if (align === 'end') return cur + a1 - p1;
    if (align === 'center') return cur + (a0 + a1) / 2 - (p0 + p1) / 2;
    // nearest
    if (a0 < p0 && a1 > p1) return cur;
    if ((a0 < p0 && size <= port) || (a1 > p1 && size > port)) return cur + a0 - p0;
    if ((a0 < p0 && size > port) || (a1 > p1 && size <= port)) return cur + a1 - p1;
    return cur;
  }
  const ALIGN = ['start', 'center', 'end', 'nearest'];
  method(EP, 'scrollIntoView', function scrollIntoView(arg) {
    let block = 'start', inline = 'nearest', behavior = 'auto';
    if (arg === false) block = 'end';
    else if (arg && typeof arg === 'object') {
      if (arg.block !== undefined) block = String(arg.block);
      if (arg.inline !== undefined) inline = String(arg.inline);
      if (arg.behavior !== undefined) behavior = String(arg.behavior);
      if (!ALIGN.includes(block) || !ALIGN.includes(inline) ||
        !['auto', 'instant', 'smooth'].includes(behavior)) {
        throw new TypeError('The provided value is not a valid enum value.');
      }
    }
    const m = N.metrics(this, 'scrollIntoView');
    if (!m || m.boxes.length === 0) return;
    const sm = N.scrollStyle(this);
    const margin = sm ? sm.slice(4, 8) : [0, 0, 0, 0];
    const u = union(m.clientBoxes);
    // The target: the border box grown by `scroll-margin`, moved by the
    // scrolls of the boxes below the one being scrolled.
    let t0 = [u[0] - margin[3], u[1] - margin[0]];
    let t1 = [u[0] + u[2] + margin[1], u[1] + u[3] + margin[2]];
    const inSticky = (el, box) => {
      for (let a = el; a && a !== box && a.nodeType === 1; a = a.parentElement) {
        if (G.getComputedStyle(a).position === 'sticky') return true;
      }
      return false;
    };
    const scrollBox = (box, port) => {
      const s = box === null ? N.scrollStyle(doc().documentElement) : N.scrollStyle(box);
      // A target in a sticky box (stuck to the scrollport) ignores the
      // padding, as in Gecko and Blink.
      const pad = s && !inSticky(this, box) ? s.slice(0, 4) : [0, 0, 0, 0];
      const cur = scrollPos(box);
      const x = alignAxis(cur[0], t0[0], t1[0], port[0] + pad[3], port[0] + port[2] - pad[1], inline);
      const y = alignAxis(cur[1], t0[1], t1[1], port[1] + pad[0], port[1] + port[3] - pad[2], block);
      const to = N.snapPosition(box, x, y, SNAP_END);
      const dx = to[0] - cur[0], dy = to[1] - cur[1];
      t0 = [t0[0] - dx, t0[1] - dy];
      t1 = [t1[0] - dx, t1[1] - dy];
      if (dx !== 0 || dy !== 0) performScroll(box, to[0], to[1], behavior, SNAP_END);
    };
    // Scroll containers on the way up first, innermost first; fixed
    // boxes stay where they are in the viewport.
    for (let a = this.parentElement || (this.parentNode && this.parentNode.host); a;
      a = a.parentElement || (a.parentNode && a.parentNode.host)) {
      if (scrollingRoot(a)) break;
      const s = N.scrollStyle(a);
      if (!s || !s[9]) continue;
      const am = N.metrics(a, 'scrollIntoView');
      if (!am || !am.padding) continue;
      scrollBox(a, am.padding);
    }
    if (m.fixed) return;
    const [sx, sy] = scroll();
    const vp = N.viewport();
    scrollBox(null, [sx, sy, vp[0], vp[1]]);
  });
  method(EP, 'scrollIntoViewIfNeeded', function () {
    this.scrollIntoView({ block: 'nearest' });
  });

  // `long` attributes: whole CSS pixels, as in Chrome (a viewport of
  // 1457 device px at 1.5x is 971.67 CSS px; scripts read 972).
  replaceable('innerWidth', () => Math.round(N.viewport()[0]));
  replaceable('innerHeight', () => Math.round(N.viewport()[1]));
  // The screen and the top-level browser window, from the browser (the
  // same in every frame): [x, y, w, h, availX, availY, availW, availH,
  // depth, windowX, windowY, windowW, windowH]. Without them the viewport
  // stands in for both.
  const screenInfo = () => {
    const s = N.screen();
    if (s) return s;
    const [w, h] = N.viewport();
    return [0, 0, w, h, 0, 0, w, h, 24, 0, 0, w, h];
  };
  const screenAt = (i) => Math.round(screenInfo()[i]);
  replaceable('outerWidth', () => screenAt(11));
  replaceable('outerHeight', () => screenAt(12));
  replaceable('devicePixelRatio', () => N.viewport()[2]);
  replaceable('scrollX', () => scroll()[0]);
  replaceable('scrollY', () => scroll()[1]);
  replaceable('pageXOffset', () => scroll()[0]);
  replaceable('pageYOffset', () => scroll()[1]);
  replaceable('screenX', () => screenAt(9));
  replaceable('screenY', () => screenAt(10));
  replaceable('screenLeft', () => screenAt(9));
  replaceable('screenTop', () => screenAt(10));
  global('scrollTo', windowScrollTo);
  global('scroll', windowScrollTo);
  global('scrollBy', windowScrollBy);
  // https://drafts.csswg.org/cssom-view/#dom-window-moveto: for windows a
  // script opened as popups. Every window is a tab here, which these leave
  // where it is.
  for (const name of ['moveTo', 'moveBy', 'resizeTo', 'resizeBy']) {
    N.shared.def(G, name, { writable: true, value: { [name](x, y) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute '${name}' on 'Window': 2 arguments required, but only ${arguments.length} present.`);
      x | 0; y | 0;
    } }[name] });
  }
  class Screen {
    #offset = 0;
    constructor(token = null) { if (token !== TOKEN) illegal(); }
    get width() { return this.#offset + screenAt(2); }
    get height() { return this.#offset + screenAt(3); }
    get availWidth() { return this.#offset + screenAt(6); }
    get availHeight() { return this.#offset + screenAt(7); }
    get availLeft() { return this.#offset + screenAt(4); }
    get availTop() { return this.#offset + screenAt(5); }
    get colorDepth() { return this.#offset + screenAt(8); }
    get pixelDepth() { return this.#offset + screenAt(8); }
    // Window Management API: one screen.
    get isExtended() { return this.#offset > 0; }
  }
  Object.defineProperty(Screen.prototype, Symbol.toStringTag, { value: 'Screen', configurable: true });
  global('Screen', Screen);
  const screenObject = new Screen(TOKEN);
  replaceable('screen', () => screenObject);

  const DP = Document.prototype;
  getter(DP, 'scrollingElement', function () {
    return this.compatMode === 'BackCompat' ? this.body : this.documentElement;
  });
  function hitElement(x, y) {
    const [sx, sy] = scroll();
    const vp = N.viewport();
    if (x < 0 || y < 0 || x > vp[0] || y > vp[1]) return null;
    let n = N.hit(x + sx, y + sy, 'elementFromPoint');
    while (n && n.nodeType !== 1) n = n.parentNode;
    return n;
  }
  method(DP, 'elementFromPoint', function elementFromPoint(x, y) {
    if (this !== doc()) return null;
    return hitElement(+x || 0, +y || 0) || this.documentElement;
  });
  method(DP, 'elementsFromPoint', function elementsFromPoint(x, y) {
    if (this !== doc()) return [];
    const out = [];
    for (let n = hitElement(+x || 0, +y || 0); n && n.nodeType === 1; n = n.parentNode) out.push(n);
    return out;
  });

  // ------------------------------------------------------------ CSS

  // The properties the style crate parses (longhands, shorthands, legacy
  // aliases): `CSS.supports()` and the attributes of CSSStyleDeclaration.
  const UNITLESS = new Set(
    ('opacity z-index line-height flex flex-grow flex-shrink order font-weight zoom orphans widows column-count fill-opacity ' +
      'grid-row grid-column grid-area grid-row-start grid-row-end grid-column-start grid-column-end ' +
      'tab-size animation-iteration-count aspect-ratio scale stroke-opacity stroke-miterlimit stop-opacity flood-opacity ' +
      '-webkit-line-clamp').split(' '),
  );
  function normName(name) {
    name = String(name);
    return name.startsWith('--') ? name : name.toLowerCase();
  }
  // Inline style backend: the element's `style` attribute, whose
  // declarations the bindings keep parsed (N.style*: cssom_style.rs). The
  // class's methods call those natives directly (`el` set).
  function inlineBackend(el) {
    return {
      readonly: false,
      el,
      list: () => N.styleNames(el).map((n) => [n]),
      text: () => N.styleText(el),
      setText: (v) => N.styleSetText(el, String(v)),
    };
  }
  // Computed style backend (read-only snapshot refreshed when the DOM or
  // the layout inputs change).
  // Reading a property other than the layout-dependent ones resolves only
  // styles (no layout): scripts that alternate style writes and reads
  // (animation libraries converting units) would otherwise lay out the
  // whole document on every read.
  const LAYOUT_DEPENDENT = new Set(['width', 'height', 'inline-size', 'block-size', 'grid-template-rows', 'grid-template-columns', 'transform-origin', '-webkit-transform-origin']);
  // (A class: scripts call getComputedStyle for a property or two of many
  // elements, and closures for each would cost more than the values.)
  class ComputedBackend {
    constructor(el, pseudo) {
      this.el = null;
      this.readonly = true;
      this.computed = true;
      this.target = el;
      this.pseudo = pseudo;
      // [version, entries, by name], once every value was asked for.
      this.snapshot = null;
    }
    list() {
      const v = N.version();
      if (!this.snapshot || this.snapshot[0] !== v) {
        const flat = N.style(this.target, this.pseudo, true);
        const entries = [];
        let i = 0;
        for (; i < flat.length && flat[i] !== null; i += 2) entries.push([flat[i], flat[i + 1], '']);
        // (The shorthands have values, and are not listed.)
        const names = new Map(entries);
        for (i += 1; i < flat.length; i += 2) names.set(flat[i], flat[i + 1]);
        this.snapshot = [v, entries, names];
      }
      return this.snapshot[1];
    }
    text() { return ''; }
    setText() { throw domError('The declaration is read-only.', 'NoModificationAllowedError'); }
    value(name) {
      const all = this.snapshot;
      if (all && all[0] === N.version()) {
        // A snapshot of every value is current: read it.
        const value = all[2].get(name);
        if (value !== undefined || name.startsWith('--')) return value === undefined ? '' : value;
        // (It may be another name of a property.)
      }
      // Otherwise ask for this one value (scripts reading a property or
      // two of many elements would serialize every property each time).
      const value = N.styleProp(this.target, this.pseudo, LAYOUT_DEPENDENT.has(name), name);
      return value === undefined ? '' : value;
    }
    get(name) { return [name, this.value(name), '']; }
    set() { throw domError('The declaration is read-only.', 'NoModificationAllowedError'); }
  }

  class CSSStyleDeclaration {
    constructor(token, backend) {
      if (token !== TOKEN) illegal();
      if (!styleAttributes) defineStyleAttributes();
      hidden.set(this, backend);
    }
    get cssText() { return hidden.get(this).text(); }
    set cssText(v) { hidden.get(this).setText(v); }
    get length() { return hidden.get(this).list().length; }
    get parentRule() { return null; }
    item(i) {
      const l = hidden.get(this).list();
      i = i >>> 0;
      return i < l.length ? l[i][0] : '';
    }
    getPropertyValue(name) {
      const b = hidden.get(this);
      if (b.el) return N.styleGet(b.el, `${name}`, false);
      if (b.computed) return b.value(normName(name));
      const e = b.get(normName(name));
      return e ? e[1] : '';
    }
    getPropertyPriority(name) {
      const b = hidden.get(this);
      if (b.el) return N.styleGet(b.el, `${name}`, true);
      const e = b.get(normName(name));
      return e ? e[2] : '';
    }
    setProperty(name, value, priority = '') {
      const b = hidden.get(this);
      if (b.el) {
        N.styleSet(b.el, `${name}`, value === null || value === undefined ? '' : String(value), String(priority));
        return;
      }
      // (A read-only declaration: getComputedStyle's.)
      name = normName(name);
      if (value === null || value === undefined) value = '';
      value = String(value).trim();
      priority = String(priority).toLowerCase();
      if (priority !== '' && priority !== 'important') return;
      b.set(name, value, priority);
    }
    removeProperty(name) {
      const b = hidden.get(this);
      if (b.el) {
        name = `${name}`;
        const old = N.styleGet(b.el, name, false);
        N.styleSet(b.el, name, '', '');
        return old;
      }
      const old = this.getPropertyValue(name);
      hidden.get(this).set(normName(name), '', '');
      return old;
    }
    get cssFloat() { return this.getPropertyValue('float'); }
    set cssFloat(v) { this.setProperty('float', v); }
    [Symbol.iterator]() {
      return hidden.get(this).list().map((p) => p[0])[Symbol.iterator]();
    }
  }
  const SDP = CSSStyleDeclaration.prototype;
  function styleAccessor(prop, name) {
    const layout = LAYOUT_DEPENDENT.has(prop);
    Object.defineProperty(SDP, name, {
      get() {
        const b = hidden.get(this);
        if (b && b.el) return N.styleGet(b.el, prop, false);
        if (b && b.computed && b.snapshot === null) {
          // (What `value` asks for, without the calls on the way.)
          const value = N.styleProp(b.target, b.pseudo, layout, prop);
          return value === undefined ? '' : value;
        }
        return b && b.computed ? b.value(prop) : this.getPropertyValue(prop);
      },
      set(v) {
        const b = hidden.get(this);
        if (typeof v === 'number' && v !== 0 && !UNITLESS.has(prop) && !(b && b.readonly)) return;
        if (b && b.el) {
          N.styleSet(b.el, prop, v === null || v === undefined ? '' : String(v), '');
          return;
        }
        this.setProperty(prop, v);
      },
      configurable: true,
      enumerable: true,
    });
  }
  // CSSOM: the camel-cased attribute of every supported property
  // (`-moz-x` → `MozX`), the webkit-cased one of `-webkit-x` (`webkitX`),
  // and the dashed one of names with a dash, as [property, attribute]
  // pairs computed natively. A realm has about 1 000 of them, defined when
  // the first declaration is made or the interface is first used (its
  // globals are defined on first use, see view.rs `n_lazy_global`): the
  // prototype is reachable no other way.
  let styleAttributes = false;
  function defineStyleAttributes() {
    if (styleAttributes) return;
    styleAttributes = true;
    const names = N.cssAttributeNames();
    for (let i = 0; i + 1 < names.length; i += 2) styleAccessor(names[i], names[i + 1]);
  }
  N.lazyGlobal('CSSStyleDeclaration', CSSStyleDeclaration, defineStyleAttributes);
  N.lazyGlobal('CSS2Properties', CSSStyleDeclaration, defineStyleAttributes);
  // The class itself, for compat.js's subclasses (which takes this and
  // deletes it before any page script): reading the global would define
  // the attributes at startup.
  Object.defineProperty(G, '__rustomiumStyleDeclaration', {
    value: CSSStyleDeclaration, configurable: true, enumerable: false, writable: false,
  });

  const inlineStyles = new WeakMap();
  getter(EP, 'style', function () {
    let s = inlineStyles.get(this);
    if (!s) {
      s = new CSSStyleDeclaration(TOKEN, inlineBackend(this));
      inlineStyles.set(this, s);
    }
    return s;
  }, function (v) {
    this.style.cssText = v;
  });
  getter(EP, 'attributeStyleMap', function () { return undefined; });

  global('getComputedStyle', function getComputedStyle(el, pseudo) {
    // Elements of any window (a frame's, through `parent.getComputedStyle`).
    if (!isElement(el)) throw new TypeError("Failed to execute 'getComputedStyle': parameter 1 is not of type 'Element'.");
    let p = null;
    if (typeof pseudo === 'string') {
      const t = pseudo.replace(/^::?/, '').toLowerCase();
      if (t === 'before' || t === 'after') p = t;
    }
    return new CSSStyleDeclaration(TOKEN, new ComputedBackend(el, p));
  });

  const CSSNS = {
    // WebIDL overloads: `supports(conditionText)` with one argument,
    // `supports(property, value)` with two (parsed by the style crate).
    supports(prop, value) {
      if (arguments.length === 0) throw new TypeError("Failed to execute 'supports' on 'CSS': 1 argument required, but only 0 present.");
      if (arguments.length === 1) return N.cssSupportsCondition(`${prop}`);
      return N.cssSupports(`${prop}`, `${value}`);
    },
    // CSS Properties and Values API: `PropertyDefinition` members are read
    // in WebIDL dictionary order (inherits, initialValue, name, syntax).
    registerProperty(definition) {
      const fail = (m) => `Failed to execute 'registerProperty' on 'CSS': ${m}`;
      if (arguments.length === 0) throw new TypeError(fail('1 argument required, but only 0 present.'));
      if (definition === null || (typeof definition !== 'object' && typeof definition !== 'function')) {
        if (definition !== undefined) throw new TypeError(fail("The provided value is not of type 'PropertyDefinition'."));
      }
      const d = definition || {};
      const inherits = d.inherits;
      if (inherits === undefined) throw new TypeError(fail("required member inherits is undefined."));
      const initialValue = d.initialValue;
      const initial = initialValue === undefined ? null : `${initialValue}`;
      const name = d.name;
      if (name === undefined) throw new TypeError(fail("required member name is undefined."));
      const nameText = `${name}`;
      const syntax = d.syntax === undefined ? '*' : `${d.syntax}`;
      switch (N.cssRegisterProperty(G.document, nameText, syntax, !!inherits, initial)) {
        case 0: return undefined;
        case 2: throw domError(fail(`The name provided has already been registered.`), 'InvalidModificationError');
        default: throw domError(fail(`The registration of '${nameText}' is invalid.`), 'SyntaxError');
      }
    },
    escape(s) {
      return String(s).replace(/([\0-\x1f\x7f]|^-?\d)|^-$|[^\x80-￿\w-]/g, (ch, code) =>
        code ? `\\${ch.charCodeAt(0).toString(16)} ` : `\\${ch}`,
      );
    },
  };
  global('CSS', CSSNS);

  // ----------------------------------------- CSS Custom Highlight API
  // (https://drafts.csswg.org/css-highlight-api-1/): Highlight (a setlike
  // of ranges with a priority and a type) and the document's
  // HighlightRegistry (`CSS.highlights`, a maplike of names), whose
  // contents the engine paints with the `::highlight(name)` styles
  // (`N.setHighlights`, lowest priority first).
  // Set and Map intrinsics (the setlike / maplike members work even if a
  // page tampered with Set.prototype or Map.prototype).
  const SetP = Set.prototype, MapP = Map.prototype;
  const SET_ = {
    add: SetP.add, has: SetP.has, delete: SetP.delete, clear: SetP.clear,
    values: SetP.values, entries: SetP.entries,
    size: Object.getOwnPropertyDescriptor(SetP, 'size').get,
  };
  const MAP_ = {
    get: MapP.get, set: MapP.set, has: MapP.has, delete: MapP.delete, clear: MapP.clear,
    keys: MapP.keys, values: MapP.values, entries: MapP.entries,
    size: Object.getOwnPropertyDescriptor(MapP, 'size').get,
  };
  const setList = (set) => Array.from(SET_.values.call(set));
  const mapList = (map) => Array.from(MAP_.entries.call(map));
  const isAbstractRange = (r) => (G.Range && r instanceof G.Range) || (G.StaticRange && r instanceof G.StaticRange);
  const HIGHLIGHT_TYPES = ['highlight', 'spelling-error', 'grammar-error'];
  const highlightData = new WeakMap();
  const highlightOf = (h) => {
    const d = highlightData.get(h);
    if (!d) throw new TypeError('Illegal invocation');
    return d;
  };
  // `long` conversion.
  const toLong = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    return Number(BigInt.asIntN(32, BigInt(Math.trunc(n))));
  };
  let registry = null;
  const syncHighlights = () => {
    if (!registry) return;
    const list = mapList(registryData.get(registry).map).map(([name, h], order) => ({ name, h, order }));
    list.sort((a, b) => highlightOf(a.h).priority - highlightOf(b.h).priority || a.order - b.order);
    N.setHighlights(list.map(({ name, h }) => [name, ...setList(highlightOf(h).set)]));
  };
  class Highlight {
    constructor(...initialRanges) {
      const d = { set: new Set(), priority: 0, type: 'highlight' };
      highlightData.set(this, d);
      for (const r of initialRanges) {
        if (!isAbstractRange(r)) {
          throw new TypeError("Failed to construct 'Highlight': parameter is not of type 'AbstractRange'.");
        }
        SET_.add.call(d.set, r);
      }
    }
    get priority() { return highlightOf(this).priority; }
    set priority(v) {
      highlightOf(this).priority = toLong(v);
      syncHighlights();
    }
    get type() { return highlightOf(this).type; }
    set type(v) {
      const t = String(v);
      // Invalid enumeration values are ignored.
      if (HIGHLIGHT_TYPES.includes(t)) highlightOf(this).type = t;
    }
    get size() { return SET_.size.call(highlightOf(this).set); }
    has(range) { return SET_.has.call(highlightOf(this).set, range); }
    add(range) {
      const d = highlightOf(this);
      if (!isAbstractRange(range)) {
        throw new TypeError("Failed to execute 'add' on 'Highlight': parameter 1 is not of type 'AbstractRange'.");
      }
      if (!SET_.has.call(d.set, range)) {
        SET_.add.call(d.set, range);
        syncHighlights();
      }
      return this;
    }
    delete(range) {
      const r = SET_.delete.call(highlightOf(this).set, range);
      if (r) syncHighlights();
      return r;
    }
    clear() {
      const d = highlightOf(this);
      if (SET_.size.call(d.set)) {
        SET_.clear.call(d.set);
        syncHighlights();
      }
    }
    forEach(callback, thisArg) {
      const d = highlightOf(this);
      if (typeof callback !== 'function') throw new TypeError("Failed to execute 'forEach' on 'Highlight': The callback provided as parameter 1 is not a function.");
      for (const r of setList(d.set)) callback.call(thisArg, r, r, this);
    }
    values() { return SET_.values.call(highlightOf(this).set); }
    entries() { return SET_.entries.call(highlightOf(this).set); }
  }
  Object.defineProperty(Highlight.prototype, 'keys', { value: Highlight.prototype.values, writable: true, configurable: true });
  Object.defineProperty(Highlight.prototype, Symbol.iterator, { value: Highlight.prototype.values, writable: true, configurable: true });
  Object.defineProperty(Highlight.prototype, Symbol.toStringTag, { value: 'Highlight', configurable: true });
  global('Highlight', Highlight);

  const registryData = new WeakMap();
  const registryOf = (r) => {
    const d = registryData.get(r);
    if (!d) throw new TypeError('Illegal invocation');
    return d;
  };
  class HighlightRegistry {
    constructor(token) {
      if (token !== TOKEN) illegal();
      registryData.set(this, { map: new Map() });
    }
    get size() { return MAP_.size.call(registryOf(this).map); }
    has(name) { return MAP_.has.call(registryOf(this).map, String(name)); }
    get(name) { return MAP_.get.call(registryOf(this).map, String(name)); }
    set(name, highlight) {
      const d = registryOf(this);
      const key = String(name);
      if (!highlightData.has(highlight)) {
        throw new TypeError("Failed to execute 'set' on 'HighlightRegistry': parameter 2 is not of type 'Highlight'.");
      }
      MAP_.set.call(d.map, key, highlight);
      syncHighlights();
      return this;
    }
    delete(name) {
      const r = MAP_.delete.call(registryOf(this).map, String(name));
      if (r) syncHighlights();
      return r;
    }
    clear() {
      const d = registryOf(this);
      if (MAP_.size.call(d.map)) {
        MAP_.clear.call(d.map);
        syncHighlights();
      }
    }
    forEach(callback, thisArg) {
      const d = registryOf(this);
      if (typeof callback !== 'function') throw new TypeError("Failed to execute 'forEach' on 'HighlightRegistry': The callback provided as parameter 1 is not a function.");
      for (const [k, v] of mapList(d.map)) callback.call(thisArg, v, k, this);
    }
    entries() { return MAP_.entries.call(registryOf(this).map); }
    keys() { return MAP_.keys.call(registryOf(this).map); }
    values() { return MAP_.values.call(registryOf(this).map); }
    // The highlights over the viewport point (x, y), topmost first, with
    // their ranges there.
    highlightsFromPoint(x, y, options) {
      const d = registryOf(this);
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'highlightsFromPoint' on 'HighlightRegistry': 2 arguments required, but only ${arguments.length} present.`);
      const px = Number(x), py = Number(y);
      if (!Number.isFinite(px) || !Number.isFinite(py)) {
        throw new TypeError("Failed to execute 'highlightsFromPoint' on 'HighlightRegistry': The provided float value is non-finite.");
      }
      if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
        throw new TypeError("Failed to execute 'highlightsFromPoint' on 'HighlightRegistry': The provided value is not of type 'HighlightsFromPointOptions'.");
      }
      const roots = (options && options.shadowRoots) ? Array.from(options.shadowRoots) : [];
      for (const r of roots) {
        if (!(G.ShadowRoot && r instanceof G.ShadowRoot)) {
          throw new TypeError("Failed to execute 'highlightsFromPoint' on 'HighlightRegistry': Failed to read the 'shadowRoots' property from 'HighlightsFromPointOptions': Failed to convert value to 'ShadowRoot'.");
        }
      }
      const doc = G.document;
      const inScope = (node) => {
        const root = node.getRootNode();
        return root === doc || roots.includes(root);
      };
      const hits = (r) => {
        if (!inScope(r.startContainer) || !inScope(r.endContainer)) return false;
        let live = r;
        if (!(G.Range && r instanceof G.Range)) {
          try {
            live = doc.createRange();
            live.setStart(r.startContainer, r.startOffset);
            live.setEnd(r.endContainer, r.endOffset);
          } catch (e) {
            return false;
          }
        }
        for (const rect of live.getClientRects()) {
          if (px >= rect.left && px < rect.right && py >= rect.top && py < rect.bottom) return true;
        }
        return false;
      };
      const list = mapList(d.map).map(([, h], order) => ({ h, order }));
      list.sort((a, b) => highlightOf(b.h).priority - highlightOf(a.h).priority || b.order - a.order);
      const out = [];
      const seen = [];
      for (const { h } of list) {
        if (seen.includes(h)) continue;
        seen.push(h);
        const ranges = setList(highlightOf(h).set).filter(hits);
        if (ranges.length) out.push({ highlight: h, ranges });
      }
      return out;
    }
  }
  Object.defineProperty(HighlightRegistry.prototype, Symbol.iterator, { value: HighlightRegistry.prototype.entries, writable: true, configurable: true });
  Object.defineProperty(HighlightRegistry.prototype, Symbol.toStringTag, { value: 'HighlightRegistry', configurable: true });
  global('HighlightRegistry', HighlightRegistry);
  Object.defineProperty(CSSNS, 'highlights', {
    get() {
      if (!registry) registry = new HighlightRegistry(TOKEN);
      return registry;
    },
    enumerable: true,
    configurable: true,
  });

  // ------------------------------------------------------------ matchMedia

  const watchedQueries = new Set();
  class MediaQueryList extends EventTarget {
    constructor(token = null, query) {
      if (token !== TOKEN) illegal();
      super();
      hidden.set(this, { query, last: N.media(query), onchange: null });
    }
    get media() { return hidden.get(this).query; }
    get matches() { return N.media(hidden.get(this).query); }
    addListener(cb) {
      if (typeof cb === 'function' || typeof cb === 'object' && cb !== null) {
        watchedQueries.add(this);
        this.addEventListener('change', cb);
      }
    }
    removeListener(cb) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'removeListener' on 'MediaQueryList': 1 argument required, but only 0 present.");
      this.removeEventListener('change', cb);
    }
    addEventListener(type, cb, opts) {
      if (type === 'change') watchedQueries.add(this);
      return super.addEventListener(type, cb, opts);
    }
    get onchange() { return hidden.get(this).onchange; }
    set onchange(v) {
      const st = hidden.get(this);
      if (!st.wrapper) {
        st.wrapper = (e) => { if (typeof st.onchange === 'function') st.onchange.call(this, e); };
        this.addEventListener('change', st.wrapper);
      }
      st.onchange = typeof v === 'function' ? v : null;
    }
  }
  Object.defineProperty(MediaQueryList.prototype, Symbol.toStringTag, { value: 'MediaQueryList', configurable: true });
  global('MediaQueryList', MediaQueryList);
  global('matchMedia', function matchMedia(query) {
    return new MediaQueryList(TOKEN, String(query).trim());
  });

  // ------------------------------------------------------------ focus

  const FOCUSABLE = /^(A|AREA|BUTTON|INPUT|SELECT|TEXTAREA|IFRAME|SUMMARY)$/;
  const SVG_NS = 'http://www.w3.org/2000/svg';
  const SVG_GRAPHIC = /^(a|circle|ellipse|foreignObject|g|image|line|path|polygon|polyline|rect|svg|switch|text|textPath|tspan|use)$/;
  // SVG elements whose content is not drawn where it is.
  const NEVER_DRAWN = 'defs, symbol, clipPath, mask, marker, pattern, linearGradient, radialGradient, filter';
  function isFocusable(el) {
    if (!el || el.nodeType !== 1 || !el.isConnected) return false;
    if (N.inert(el)) return false;
    if (el.hasAttribute('disabled') && /^(BUTTON|INPUT|SELECT|TEXTAREA)$/.test(el.tagName)) return false;
    if (el.namespaceURI === SVG_NS && !(SVG_GRAPHIC.test(el.localName) && !el.closest(NEVER_DRAWN))) return false;
    if (/^[\t\n\f\r ]*[-+]?\d/.test(el.getAttribute('tabindex'))) return true;
    if (el.isContentEditable || el.getAttribute('contenteditable') === 'true') return true;
    if (el.tagName === 'A' || el.tagName === 'AREA') return el.hasAttribute('href');
    if (el.localName === 'a' && el.namespaceURI === SVG_NS) {
      return el.hasAttribute('href') || el.hasAttributeNS('http://www.w3.org/1999/xlink', 'href');
    }
    if (el.tagName === 'INPUT' && (el.getAttribute('type') || '').toLowerCase() === 'hidden') return false;
    // Media elements with the UA's controls (as rustomium_forms::owner).
    if (el.tagName === 'AUDIO' || el.tagName === 'VIDEO') return el.hasAttribute('controls');
    return FOCUSABLE.test(el.tagName);
  }
  function fireFocus(target, type, related) {
    const bubbles = type === 'focusin' || type === 'focusout';
    N.dispatch(target, trusted(new FocusEvent(type, { bubbles, composed: true, relatedTarget: related, view: G })));
  }
  function setFocus(el) {
    const old = N.focused();
    if (old === el) return;
    N.setFocused(el);
    if (old) {
      fireFocus(old, 'blur', el);
      fireFocus(old, 'focusout', el);
    }
    if (el && N.focused() === el) {
      fireFocus(el, 'focus', old);
      fireFocus(el, 'focusin', old);
    }
  }
  method(HP, 'focus', function focus() {
    if (isFocusable(this)) setFocus(this);
  });
  method(HP, 'blur', function blur() {
    if (N.focused() === this) setFocus(null);
  });
  N.setHook('focusAt', function (target) {
    let el = target;
    while (el && !isFocusable(el)) el = el.parentElement;
    setFocus(el || null);
  });
  N.setHook('focusedElement', () => N.focused());

  // ------------------------------------------------------------ input events

  const MOUSE_TYPES = new Set(['mousedown', 'mouseup', 'click', 'auxclick', 'dblclick', 'contextmenu',
    'mousemove', 'mouseover', 'mouseout', 'mouseenter', 'mouseleave']);
  const NON_BUBBLING = new Set(['mouseenter', 'mouseleave', 'pointerenter', 'pointerleave']);
  const NON_CANCELABLE = new Set(['mouseenter', 'mouseleave', 'pointerenter', 'pointerleave', 'pointercancel']);
  N.setHook('dispatchInput', function (type, target, init) {
    let Ctor = Event;
    if (type.startsWith('pointer')) Ctor = G.PointerEvent || MouseEvent;
    else if (MOUSE_TYPES.has(type)) Ctor = MouseEvent;
    else if (type === 'wheel') Ctor = WheelEvent;
    else if (type.startsWith('key')) Ctor = KeyboardEvent;
    else if ((type === 'input' || type === 'beforeinput') && G.InputEvent) Ctor = InputEvent;
    else if (type === 'focus' || type === 'blur' || type === 'focusin' || type === 'focusout') Ctor = FocusEvent;
    // Form events (input, change, submit, invalid, …) pass their own flags.
    if (!('bubbles' in init)) init.bubbles = !NON_BUBBLING.has(type);
    if (!('cancelable' in init)) init.cancelable = !NON_CANCELABLE.has(type);
    // Enter / leave events are not composed (UI Events §4.3.4).
    init.composed = !NON_BUBBLING.has(type);
    init.view = G;
    const e = trusted(new Ctor(type, init));
    return N.dispatch(target, e);
  });
  // Pointer capture (https://w3c.github.io/pointerevents/#pointer-capture),
  // per pointer: the mouse, pointerId 1 (as the embedder dispatches it),
  // and the active touch contacts (`touchInput` below). Their pending and
  // current capture target overrides:
  const captures = new Map();
  const MOUSE_POINTER = 1;
  // pointerId -> touch contact (see `touchInput`).
  const touchPointers = new Map();
  const captureOf = (id) => {
    let c = captures.get(id);
    if (!c) {
      c = { pending: null, current: null, buttons: 0 };
      captures.set(id, c);
    }
    return c;
  };
  const capturedPointer = (pointerId, what) => {
    // `long pointerId`.
    const id = Number(pointerId) | 0;
    if (id !== MOUSE_POINTER && !touchPointers.has(id)) {
      throw domError(`Failed to execute '${what}' on 'Element': No active pointer with the given id is found.`, 'NotFoundError');
    }
    return id;
  };
  // A pending target that left its document is cleared.
  const pendingCapture = (c) => {
    if (c.pending && !c.pending.isConnected) c.pending = null;
    return c.pending;
  };
  method(EP, 'setPointerCapture', function setPointerCapture(pointerId) {
    const c = captureOf(capturedPointer(pointerId, 'setPointerCapture'));
    if (!this.isConnected) {
      throw domError("Failed to execute 'setPointerCapture' on 'Element': InvalidStateError", 'InvalidStateError');
    }
    // Only while a button is pressed; otherwise it fails silently.
    if (c.buttons === 0) return;
    c.pending = this;
  });
  method(EP, 'releasePointerCapture', function releasePointerCapture(pointerId) {
    const c = captureOf(capturedPointer(pointerId, 'releasePointerCapture'));
    if (pendingCapture(c) !== this) return;
    c.pending = null;
  });
  method(EP, 'hasPointerCapture', function hasPointerCapture(pointerId) {
    const c = captures.get(Number(pointerId) | 0);
    return !!c && pendingCapture(c) === this;
  });
  const fireCapture = (target, type, init) => {
    const e = trusted(new (G.PointerEvent || MouseEvent)(type, Object.assign({}, init, {
      bubbles: true, cancelable: false, composed: true, detail: 0, view: G,
    })));
    N.dispatch(target, e);
  };
  // "Process pending pointer capture" before a pointer event with these
  // init members (`release`: after `pointerup` / `pointercancel`, the
  // implicit release first). Returns the capture target (null: none).
  function processPointerCapture(init, release) {
    const id = typeof init.pointerId === 'number' ? init.pointerId : MOUSE_POINTER;
    const c = captureOf(id);
    if (typeof init.buttons === 'number') c.buttons = init.buttons;
    if (release) c.pending = null;
    // A capture target that left its document hands over to the document.
    if (c.current && !c.current.isConnected) {
      c.current = c.current.ownerDocument || doc();
    }
    const pending = pendingCapture(c);
    if (c.current && c.current !== pending) {
      const lost = c.current;
      c.current = null;
      fireCapture(lost, 'lostpointercapture', init);
    }
    const got = pending && pending !== c.current;
    // Listeners of `gotpointercapture` may change the pending target again:
    // that is processed with the next pointer event.
    c.current = pending;
    if (got) fireCapture(pending, 'gotpointercapture', init);
    return c.current && c.current.isConnected ? c.current : null;
  }
  N.setHook('processPointerCapture', processPointerCapture);

  // ------------------------------------------------------------ touch

  // Touch Events (https://w3c.github.io/touch-events/): Touch, TouchList
  // and TouchEvent (always exposed, as in Chrome), the `ontouch*` event
  // handlers (only with a touch screen: `navigator.maxTouchPoints`).
  const TOUCH_FIELDS = ['clientX', 'clientY', 'screenX', 'screenY', 'pageX', 'pageY',
    'radiusX', 'radiusY', 'rotationAngle', 'force', 'altitudeAngle', 'azimuthAngle'];
  const touchData = new WeakMap();
  class Touch {
    constructor(init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'Touch': 1 argument required, but only 0 present.");
      if (init === null || typeof init !== 'object') {
        throw new TypeError("Failed to construct 'Touch': The provided value is not of type 'TouchInit'.");
      }
      if (init.identifier === undefined) {
        throw new TypeError("Failed to construct 'Touch': Failed to read the 'identifier' property from 'TouchInit': Required member is undefined.");
      }
      const identifier = Number(init.identifier) | 0;
      const target = init.target;
      if (target === undefined) {
        throw new TypeError("Failed to construct 'Touch': Failed to read the 'target' property from 'TouchInit': Required member is undefined.");
      }
      if (!(target instanceof EventTarget)) {
        throw new TypeError("Failed to construct 'Touch': Failed to read the 'target' property from 'TouchInit': Failed to convert value to 'EventTarget'.");
      }
      const d = { identifier, target, touchType: init.touchType === 'stylus' ? 'stylus' : 'direct' };
      if (init.touchType !== undefined && init.touchType !== 'direct' && init.touchType !== 'stylus') {
        throw new TypeError(`Failed to construct 'Touch': The provided value '${init.touchType}' is not a valid enum value of type TouchType.`);
      }
      for (const k of TOUCH_FIELDS) {
        const v = init[k] === undefined ? 0 : Number(init[k]);
        if (!Number.isFinite(v)) throw new TypeError(`Failed to construct 'Touch': The provided double value is non-finite.`);
        d[k] = v;
      }
      touchData.set(this, d);
    }
  }
  // The TouchEvents being dispatched by the user agent (innermost last).
  const touchDispatch = [];
  // Retargets `a` against `b` (DOM "retarget"): out of the shadow trees
  // that are not shadow-including ancestors of `b`.
  function retargetNode(a, b) {
    const isAncestor = (root, n) => {
      while (n) {
        if (n === root) return true;
        n = n.parentNode || (G.ShadowRoot && n instanceof G.ShadowRoot ? n.host : null);
      }
      return false;
    };
    for (;;) {
      if (!(a instanceof Node)) return a;
      const root = a.getRootNode();
      if (!(G.ShadowRoot && root instanceof G.ShadowRoot)) return a;
      if (b instanceof Node && isAncestor(root, b)) return a;
      a = root.host;
    }
  }
  for (const k of ['identifier', 'target', ...TOUCH_FIELDS, 'touchType']) {
    getter(Touch.prototype, k, function () {
      const d = touchData.get(this);
      if (!d) throw new TypeError('Illegal invocation');
      // The touches of the user agent's events are retargeted like the
      // event's target: against the current target while the event is
      // dispatched, and out of every shadow tree afterwards.
      if (k === 'target' && d.trusted) {
        const e = touchDispatch[touchDispatch.length - 1];
        return retargetNode(d.target, e ? e.currentTarget : null);
      }
      return d[k];
    });
  }
  Object.defineProperty(Touch.prototype, Symbol.toStringTag, { value: 'Touch', configurable: true });
  const touchLists = new WeakMap();
  class TouchList {
    constructor(token, items) {
      if (token !== TOKEN) illegal();
      touchLists.set(this, items);
      items.forEach((t, i) => Object.defineProperty(this, i, { value: t, enumerable: true, configurable: true }));
    }
    get length() { return touchLists.get(this).length; }
    item(index) {
      const t = touchLists.get(this)[index >>> 0];
      return t === undefined ? null : t;
    }
    *[Symbol.iterator]() { yield* touchLists.get(this); }
  }
  Object.defineProperty(TouchList.prototype, Symbol.toStringTag, { value: 'TouchList', configurable: true });
  const touchList = (items, what) => {
    if (items === undefined) return new TouchList(TOKEN, []);
    if (items === null || typeof items !== 'object' || typeof items[Symbol.iterator] !== 'function') {
      throw new TypeError(`Failed to construct 'TouchEvent': Failed to read the '${what}' property from 'TouchEventInit': The provided value cannot be converted to a sequence.`);
    }
    const list = Array.from(items);
    for (const t of list) {
      if (!touchData.has(t)) throw new TypeError(`Failed to construct 'TouchEvent': Failed to read the '${what}' property from 'TouchEventInit': Failed to convert value to 'Touch'.`);
    }
    return new TouchList(TOKEN, list);
  };
  const touchEvents = new WeakMap();
  const MODIFIER_KEYS = { Alt: 'altKey', Control: 'ctrlKey', Meta: 'metaKey', Shift: 'shiftKey' };
  class TouchEvent extends UIEvent {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'TouchEvent': 1 argument required, but only 0 present.");
      const o = init === undefined || init === null ? {} : init;
      super(type, o);
      touchEvents.set(this, {
        touches: touchList(o.touches, 'touches'),
        targetTouches: touchList(o.targetTouches, 'targetTouches'),
        changedTouches: touchList(o.changedTouches, 'changedTouches'),
        altKey: !!o.altKey, metaKey: !!o.metaKey, ctrlKey: !!o.ctrlKey, shiftKey: !!o.shiftKey,
      });
    }
    getModifierState(key) {
      const d = touchEvents.get(this);
      const k = MODIFIER_KEYS[String(key)];
      return !!(d && k && d[k]);
    }
  }
  for (const k of ['touches', 'targetTouches', 'changedTouches', 'altKey', 'metaKey', 'ctrlKey', 'shiftKey']) {
    getter(TouchEvent.prototype, k, function () {
      const d = touchEvents.get(this);
      if (!d) throw new TypeError('Illegal invocation');
      return d[k];
    });
  }
  Object.defineProperty(TouchEvent.prototype, Symbol.toStringTag, { value: 'TouchEvent', configurable: true });
  global('Touch', Touch);
  global('TouchList', TouchList);
  global('TouchEvent', TouchEvent);
  // With a touch screen: the GlobalEventHandlers members of Touch Events
  // §8 (hook `exposeTouch`: the embedder's host may come after this).
  let touchExposed = false;
  const exposeTouch = () => {
    if (touchExposed || !(N.touchPoints() > 0)) return;
    touchExposed = true;
    const targets = [G, G.HTMLElement && HTMLElement.prototype, G.SVGElement && SVGElement.prototype,
      G.MathMLElement && MathMLElement.prototype, G.Document && Document.prototype];
    for (const type of ['touchstart', 'touchend', 'touchmove', 'touchcancel']) {
      for (const t of targets) {
        if (!t) continue;
        Object.defineProperty(t, 'on' + type, {
          get: function () { return N.handlerGet(this === undefined || this === null ? G : this, type); },
          set: function (v) { N.handlerSet(this === undefined || this === null ? G : this, type, v); },
          enumerable: true, configurable: true,
        });
      }
    }
  };
  exposeTouch();
  N.setHook('exposeTouch', exposeTouch);
  // `document.createEvent('TouchEvent')` (with the legacy touch APIs).
  N.setHook('createTouchEvent', () => new TouchEvent(''));

  // ----------------------------------------------------- custom state sets
  // `ElementInternals.states` (https://html.spec.whatwg.org/#customstateset):
  // a setlike of strings whose contents `:state()` matches (reported to the
  // DOM with `N.setCustomStates`).
  let CustomStateSet = G.CustomStateSet;
  if (typeof CustomStateSet !== 'function') {
    CustomStateSet = class CustomStateSet {
      constructor() { illegal(); }
    };
    global('CustomStateSet', CustomStateSet);
  }
  const stateSets = new WeakMap();
  const stateSetOf = new WeakMap();
  const stateData = (s) => {
    const d = stateSets.get(s);
    if (!d) throw new TypeError('Illegal invocation');
    return d;
  };
  const syncStates = (d) => N.setCustomStates(d.el, [...d.set]);
  {
    const P = CustomStateSet.prototype;
    getter(P, 'size', function () { return stateData(this).set.size; });
    method(P, 'has', function has(value) { return stateData(this).set.has(String(value)); });
    method(P, 'add', function add(value) {
      const d = stateData(this);
      const v = String(value);
      if (!d.set.has(v)) {
        d.set.add(v);
        syncStates(d);
      }
      return this;
    });
    method(P, 'delete', function (value) {
      const d = stateData(this);
      const r = d.set.delete(String(value));
      if (r) syncStates(d);
      return r;
    });
    method(P, 'clear', function clear() {
      const d = stateData(this);
      if (d.set.size) {
        d.set.clear();
        syncStates(d);
      }
    });
    method(P, 'forEach', function forEach(callback, thisArg) {
      const d = stateData(this);
      if (typeof callback !== 'function') {
        throw new TypeError("Failed to execute 'forEach' on 'CustomStateSet': The callback provided as parameter 1 is not a function.");
      }
      for (const v of d.set) callback.call(thisArg, v, v, this);
    });
    method(P, 'values', function values() { return stateData(this).set.values(); });
    method(P, 'entries', function entries() { return stateData(this).set.entries(); });
    Object.defineProperty(P, 'keys', { value: P.values, writable: true, configurable: true });
    Object.defineProperty(P, Symbol.iterator, { value: P.values, writable: true, configurable: true });
    Object.defineProperty(P, Symbol.toStringTag, { value: 'CustomStateSet', configurable: true });
  }
  N.setHook('customStateSet', (internals, el) => {
    let s = stateSetOf.get(internals);
    if (!s) {
      s = Object.create(CustomStateSet.prototype);
      stateSets.set(s, { el, set: new Set() });
      stateSetOf.set(internals, s);
    }
    return s;
  });

  // Touch input from the embedder (hook `touchInput`): Pointer Events of
  // `pointerType` "touch" (implicit capture, `pointercancel` when the
  // browser pans), Touch Events, and `touch-action`
  // (https://w3c.github.io/pointerevents/#the-touch-action-css-property):
  // a contact moving more than the slop in a direction the element's
  // touch-action allows pans the nearest scroller that can move (the
  // page's own scrolling here) unless `touchstart` or the first
  // `touchmove` was canceled. Returns whether the contact was a tap: the
  // embedder then fires `click` there, after the compatibility mouse
  // events unless `touchTapMouse` says otherwise.
  const TOUCH_SLOP = 15;
  const PAN_LEFT = 1, PAN_RIGHT = 2, PAN_UP = 4, PAN_DOWN = 8, PINCH_ZOOM = 16, ALL_TOUCH = 63;
  const contacts = new Map();
  let nextTouchPointer = 2;
  const touchActionBits = (s) => {
    s = String(s || 'auto').trim();
    if (s === '' || s === 'auto') return ALL_TOUCH;
    if (s === 'none') return 0;
    if (s === 'manipulation') return PAN_LEFT | PAN_RIGHT | PAN_UP | PAN_DOWN | PINCH_ZOOM;
    let bits = 0;
    for (const w of s.split(/\s+/)) {
      bits |= ({ 'pan-x': PAN_LEFT | PAN_RIGHT, 'pan-left': PAN_LEFT, 'pan-right': PAN_RIGHT,
        'pan-y': PAN_UP | PAN_DOWN, 'pan-up': PAN_UP, 'pan-down': PAN_DOWN, 'pinch-zoom': PINCH_ZOOM })[w] || 0;
    }
    return bits;
  };
  const NO_TOUCH_ACTION = /^(inline|table-row|table-row-group|table-header-group|table-footer-group|table-column|table-column-group)$/;
  const REPLACED = /^(IMG|VIDEO|CANVAS|IFRAME|EMBED|OBJECT|INPUT|SELECT|TEXTAREA|BUTTON|svg)$/;
  const scrollsX = (cs) => /^(auto|scroll)$/.test(cs.overflowX);
  const scrollsY = (cs) => /^(auto|scroll)$/.test(cs.overflowY);
  // The touch behaviours allowed for a contact starting on `el`: per axis,
  // the intersection of the touch-action of `el` and its ancestors up to
  // the nearest one that scrolls along that axis (inclusive); pinch zoom
  // up to the root.
  function allowedTouchAction(el) {
    let x = ALL_TOUCH, y = ALL_TOUCH, all = ALL_TOUCH;
    let xDone = false, yDone = false;
    for (let e = el; e && e.nodeType === 1; e = e.parentElement) {
      const cs = G.getComputedStyle(e);
      const applies = !NO_TOUCH_ACTION.test(cs.display) || REPLACED.test(e.localName === 'svg' ? 'svg' : e.tagName);
      const bits = applies ? touchActionBits(cs.getPropertyValue('touch-action')) : ALL_TOUCH;
      if (!xDone) x &= bits;
      if (!yDone) y &= bits;
      all &= bits;
      // The root and a body whose overflow propagates to the viewport
      // scroll the viewport: the whole chain counts.
      const d = e.ownerDocument;
      const root = e === d.documentElement || (e === d.body && d.documentElement &&
        G.getComputedStyle(d.documentElement).overflow === 'visible');
      if (!root && scrollsX(cs)) xDone = true;
      if (!root && scrollsY(cs)) yDone = true;
    }
    return (x & (PAN_LEFT | PAN_RIGHT)) | (y & (PAN_UP | PAN_DOWN)) | (all & ~(PAN_LEFT | PAN_RIGHT | PAN_UP | PAN_DOWN));
  }
  // The scroller a pan moves: the nearest ancestor that can scroll along
  // the pan, or the page.
  function panScroller(el, dx, dy) {
    for (let e = el; e && e.nodeType === 1; e = e.parentElement) {
      if (e === e.ownerDocument.documentElement || e === e.ownerDocument.body) break;
      const cs = G.getComputedStyle(e);
      const canX = dx !== 0 && /^(auto|scroll)$/.test(cs.overflowX) && e.scrollWidth > e.clientWidth;
      const canY = dy !== 0 && /^(auto|scroll)$/.test(cs.overflowY) && e.scrollHeight > e.clientHeight;
      if (canX || canY) return e;
    }
    return null;
  }
  const chainOf = (el) => {
    const out = [];
    for (let e = el; e; e = e.parentNode) {
      if (e.nodeType === 1) out.push(e);
      else if (e.nodeType === 11 && e.host) e = { parentNode: e.host };
    }
    return out;
  };
  function pointerInit(c, extra) {
    return Object.assign({
      clientX: c.client[0], clientY: c.client[1], screenX: c.client[0], screenY: c.client[1],
      pageX: c.page[0], pageY: c.page[1],
      ctrlKey: c.mods[0], shiftKey: c.mods[1], altKey: c.mods[2], metaKey: c.mods[3],
      button: -1, buttons: 1, pointerId: c.pointerId, pointerType: 'touch', isPrimary: c.primary,
      width: 1, height: 1, pressure: 0.5, detail: 0, view: G,
      composed: true,
    }, extra);
  }
  const firePointer = (target, type, c, extra) => {
    if (!target || !target.isConnected) return true;
    const noBubble = type === 'pointerenter' || type === 'pointerleave';
    const init = pointerInit(c, Object.assign({
      bubbles: !noBubble, composed: !noBubble,
      cancelable: !(noBubble || type === 'pointercancel'),
    }, extra));
    return N.dispatch(target, trusted(new (G.PointerEvent || MouseEvent)(type, init)));
  };
  // Boundary events of the touch pointer moving from `c.over` to `to`.
  function touchBoundary(c, to) {
    const from = c.over && c.over.isConnected ? c.over : null;
    if (from === to) return;
    const oldChain = chainOf(from);
    const newChain = chainOf(to);
    if (from) {
      firePointer(from, 'pointerout', c, { relatedTarget: to });
      for (const a of oldChain) if (!newChain.includes(a)) firePointer(a, 'pointerleave', c, { relatedTarget: to });
    }
    if (to) {
      firePointer(to, 'pointerover', c, { relatedTarget: from });
      for (const a of newChain.slice().reverse()) if (!oldChain.includes(a)) firePointer(a, 'pointerenter', c, { relatedTarget: from });
    }
    c.over = to;
  }
  const makeTouch = (c) => {
    const t = new Touch({
      identifier: c.identifier, target: c.target,
      clientX: c.client[0], clientY: c.client[1], screenX: c.client[0], screenY: c.client[1],
      pageX: c.page[0], pageY: c.page[1], radiusX: 1, radiusY: 1, force: c.ended ? 0 : 1,
    });
    touchData.get(t).trusted = true;
    return t;
  };
  // Dispatches a TouchEvent of `type` for the changed contacts `changed`.
  function fireTouch(type, changed, cancelable) {
    const all = [...contacts.values()].filter((c) => !c.ended && c.target.isConnected);
    const current = new Map(all.map((c) => [c, makeTouch(c)]));
    const touchOf = (c) => current.get(c) || makeTouch(c);
    const touches = all.map(touchOf);
    const changedTouches = changed.map(touchOf);
    let notCanceled = true;
    // One event per target of the changed contacts.
    const targets = [];
    for (const c of changed) if (!targets.includes(c.target)) targets.push(c.target);
    for (const target of targets) {
      if (!target.isConnected) continue;
      const m = changed[0].mods;
      const e = trusted(new TouchEvent(type, {
        bubbles: true, cancelable, composed: true, view: G,
        touches, changedTouches: changedTouches.filter((t, i) => changed[i].target === target),
        targetTouches: touches.filter((t) => touchData.get(t).target === target),
        ctrlKey: m[0], shiftKey: m[1], altKey: m[2], metaKey: m[3],
      }));
      touchDispatch.push(e);
      try {
        if (!N.dispatch(target, e)) notCanceled = false;
      } finally {
        touchDispatch.pop();
      }
    }
    return notCanceled;
  }
  // The contact's pointer events stop (the browser pans, or the system
  // canceled the contact).
  function cancelPointer(c) {
    if (c.pointerCanceled) return;
    c.pointerCanceled = true;
    const capture = captures.get(c.pointerId);
    const target = (capture && capture.current) || c.over || c.target;
    processPointerCapture(pointerInit(c, { buttons: 0 }), false);
    firePointer(target, 'pointercancel', c, {
      buttons: 0, pressure: 0, clientX: 0, clientY: 0, screenX: 0, screenY: 0, pageX: 0, pageY: 0,
    });
    processPointerCapture(pointerInit(c, { buttons: 0 }), true);
    firePointer(target, 'pointerout', c, { buttons: 0, pressure: 0 });
    for (const a of chainOf(target)) firePointer(a, 'pointerleave', c, { buttons: 0, pressure: 0 });
    c.over = null;
  }
  function endContact(c) {
    contacts.delete(c.id);
    touchPointers.delete(c.pointerId);
    captures.delete(c.pointerId);
  }
  N.setHook('touchInput', function (phase, id, hit, cx, cy, px, py, ctrl, shift, alt, meta) {
    const mods = [!!ctrl, !!shift, !!alt, !!meta];
    let c = contacts.get(id);
    // Outside every element: the document element (as hit testing the
    // canvas gives).
    if (!hit && doc()) hit = doc().documentElement;
    if (phase === 'start') {
      if (c || !hit) return false;
      const others = [...contacts.values()].filter((o) => !o.ended);
      const primary = others.length === 0;
      // Multi-finger taps are no clicks.
      for (const o of others) o.multi = true;
      c = {
        id, identifier: nextTouchPointer, pointerId: nextTouchPointer++, target: hit, over: null,
        client: [cx, cy], page: [px, py], start: [cx, cy], last: [cx, cy], mods, primary,
        allowed: allowedTouchAction(hit), moved: false, panning: null, prevented: false,
        pointerCanceled: false, mouseSuppressed: false, ended: false, multi: !primary,
      };
      contacts.set(id, c);
      touchPointers.set(c.pointerId, c);
      // Implicit pointer capture of direct manipulation pointers.
      captureOf(c.pointerId).buttons = 1;
      touchBoundary(c, hit);
      processPointerCapture(pointerInit(c), false);
      captureOf(c.pointerId).pending = hit;
      if (!firePointer(hit, 'pointerdown', c, { button: 0 })) c.mouseSuppressed = true;
      if (!fireTouch('touchstart', [c], true)) c.prevented = true;
      return false;
    }
    if (!c) return false;
    c.mods = mods;
    if (phase === 'move') {
      if (cx === c.client[0] && cy === c.client[1]) return false;
      const dx = cx - c.start[0], dy = cy - c.start[1];
      c.client = [cx, cy];
      c.page = [px, py];
      if (!c.moved && Math.hypot(dx, dy) > TOUCH_SLOP) c.moved = true;
      if (!c.pointerCanceled) {
        // A new capture target gets the boundary events before
        // `gotpointercapture`.
        const cap = captureOf(c.pointerId);
        const pend = pendingCapture(cap);
        if (pend && pend !== cap.current) touchBoundary(c, pend);
        const target = processPointerCapture(pointerInit(c), false) || hit;
        touchBoundary(c, target);
        firePointer(target, 'pointermove', c, { button: -1 });
      }
      // Touch moves are cancelable until the browser pans; canceling one
      // (before a pan) keeps the contact for the page.
      if (!fireTouch('touchmove', [c], !c.panning) && !c.panning) c.prevented = true;
      // A pan starts once the contact moved past the slop in a direction
      // its touch-action allows: the browser takes the contact over.
      if (c.moved && !c.panning && !c.prevented && !c.pointerCanceled) {
        const horizontal = Math.abs(dx) >= Math.abs(dy);
        const need = horizontal ? (dx > 0 ? PAN_LEFT : PAN_RIGHT) : (dy > 0 ? PAN_UP : PAN_DOWN);
        if (c.allowed & need) {
          const axisX = c.allowed & (PAN_LEFT | PAN_RIGHT) ? 1 : 0;
          const axisY = c.allowed & (PAN_UP | PAN_DOWN) ? 1 : 0;
          c.panning = { axisX, axisY, scroller: panScroller(c.target, dx * axisX, dy * axisY) };
          cancelPointer(c);
          c.last = c.start;
        }
      }
      if (c.panning) {
        const mx = (c.last[0] - cx) * c.panning.axisX;
        const my = (c.last[1] - cy) * c.panning.axisY;
        if (c.panning.scroller && c.panning.scroller.isConnected) c.panning.scroller.scrollBy(mx, my);
        else G.scrollBy(mx, my);
      }
      c.last = [cx, cy];
      return false;
    }
    // `end` or `cancel`.
    c.client = [cx, cy];
    c.page = [px, py];
    c.ended = true;
    if (phase === 'cancel') {
      cancelPointer(c);
      fireTouch('touchcancel', [c], false);
      endContact(c);
      return false;
    }
    if (!c.pointerCanceled) {
      const target = processPointerCapture(pointerInit(c, { buttons: 0 }), false) || hit;
      touchBoundary(c, target);
      firePointer(target, 'pointerup', c, { button: 0, buttons: 0, pressure: 0 });
      processPointerCapture(pointerInit(c, { buttons: 0 }), true);
      const after = c.over && c.over.isConnected ? c.over : target;
      firePointer(after, 'pointerout', c, { buttons: 0, pressure: 0 });
      for (const a of chainOf(after)) firePointer(a, 'pointerleave', c, { buttons: 0, pressure: 0 });
    }
    const notCanceled = fireTouch('touchend', [c], true);
    endContact(c);
    if (!c.primary || c.multi || c.moved || c.panning || c.prevented || !notCanceled || c.pointerCanceled) return false;
    tapMouse = !c.mouseSuppressed;
    return true;
  });
  // Whether the last tap fires compatibility mouse events (`pointerdown`
  // was not canceled), or only `click`.
  let tapMouse = true;
  N.setHook('touchTapMouse', () => tapMouse);
  N.setHook('scrolled', function () {
    const d = doc();
    if (d) N.dispatch(d, trusted(new Event('scroll', { bubbles: true })));
  });
  const checkMedia = function () {
    for (const q of watchedQueries) {
      const st = hidden.get(q);
      const now = N.media(st.query);
      if (now !== st.last) {
        st.last = now;
        const e = trusted(new Event('change'));
        Object.defineProperty(e, 'matches', { value: now });
        Object.defineProperty(e, 'media', { value: st.query });
        N.dispatch(q, e);
      }
    }
  };
  N.setHook('viewportChanged', function () {
    N.dispatch(G, trusted(new Event('resize')));
    checkMedia();
  });
  // The screen changed (the `device-*` media features).
  N.setHook('mediaChanged', checkMedia);
  const ME = MouseEvent.prototype;
  const field = (e, name, fallback) => {
    const v = N.field(e, name);
    return typeof v === 'number' ? v : fallback();
  };
  getter(ME, 'pageX', function () { return field(this, 'pageX', () => this.clientX + scroll()[0]); });
  getter(ME, 'pageY', function () { return field(this, 'pageY', () => this.clientY + scroll()[1]); });
  getter(ME, 'x', function () { return this.clientX; });
  getter(ME, 'y', function () { return this.clientY; });
  getter(ME, 'layerX', function () { return this.pageX; });
  getter(ME, 'layerY', function () { return this.pageY; });
  getter(ME, 'offsetX', function () {
    return field(this, 'offsetX', () => {
      const t = this.target;
      return t && t.getBoundingClientRect ? this.clientX - t.getBoundingClientRect().left : this.clientX;
    });
  });
  getter(ME, 'offsetY', function () {
    return field(this, 'offsetY', () => {
      const t = this.target;
      return t && t.getBoundingClientRect ? this.clientY - t.getBoundingClientRect().top : this.clientY;
    });
  });
  if (!('movementX' in ME)) {
    getter(ME, 'movementX', function () { return field(this, 'movementX', () => 0); });
    getter(ME, 'movementY', function () { return field(this, 'movementY', () => 0); });
  }

  // ------------------------------------------------------------ URL

  const urlParams = new WeakMap();
  class URLSearchParams {
    constructor(init = '') {
      let list = [];
      if (init instanceof URLSearchParams) list = hidden.get(init).list.map((p) => p.slice());
      else if (init !== null && typeof init === 'object' && typeof init[Symbol.iterator] === 'function') {
        for (const pair of init) {
          const p = Array.from(pair);
          if (p.length !== 2) throw new TypeError("Failed to construct 'URLSearchParams': Each query pair must be [name, value].");
          list.push([String(p[0]), String(p[1])]);
        }
      } else if (init !== null && typeof init === 'object') {
        for (const k of Object.keys(init)) list.push([k, String(init[k])]);
      } else {
        let s = String(init);
        if (s.startsWith('?')) s = s.slice(1);
        list = pairs(N.formParse(s));
      }
      hidden.set(this, { list, url: null });
    }
    get size() { return hidden.get(this).list.length; }
    append(k, v) { hidden.get(this).list.push([String(k), String(v)]); update(this); }
    delete(k, v) {
      const st = hidden.get(this);
      k = String(k);
      st.list = st.list.filter((p) => !(p[0] === k && (v === undefined || p[1] === String(v))));
      update(this);
    }
    get(k) { const p = hidden.get(this).list.find((p) => p[0] === String(k)); return p ? p[1] : null; }
    getAll(k) { return hidden.get(this).list.filter((p) => p[0] === String(k)).map((p) => p[1]); }
    has(k, v) { return hidden.get(this).list.some((p) => p[0] === String(k) && (v === undefined || p[1] === String(v))); }
    set(k, v) {
      const st = hidden.get(this);
      k = String(k);
      const i = st.list.findIndex((p) => p[0] === k);
      if (i < 0) st.list.push([k, String(v)]);
      else {
        st.list[i] = [k, String(v)];
        st.list = st.list.filter((p, j) => j <= i || p[0] !== k);
      }
      update(this);
    }
    sort() {
      const st = hidden.get(this);
      st.list = st.list.map((p, i) => [p, i]).sort((a, b) => (a[0][0] < b[0][0] ? -1 : a[0][0] > b[0][0] ? 1 : a[1] - b[1])).map((x) => x[0]);
      update(this);
    }
    toString() { return N.formSerialize(hidden.get(this).list.flat()); }
    // (Live, by position, as Web IDL's iterables are: the pairs that a
    // callback deletes are not visited. core-js tests this and, where it
    // fails, replaces URL and URLSearchParams with its own, much slower.)
    forEach(cb, thisArg) {
      const st = hidden.get(this);
      if (typeof cb !== 'function') throw new TypeError("Failed to execute 'forEach' on 'URLSearchParams': parameter 1 is not of type 'Function'.");
      for (let i = 0; i < st.list.length; i++) {
        const p = st.list[i];
        cb.call(thisArg, p[1], p[0], this);
      }
    }
    *entries() { const st = hidden.get(this); for (let i = 0; i < st.list.length; i++) yield [st.list[i][0], st.list[i][1]]; }
    *keys() { const st = hidden.get(this); for (let i = 0; i < st.list.length; i++) yield st.list[i][0]; }
    *values() { const st = hidden.get(this); for (let i = 0; i < st.list.length; i++) yield st.list[i][1]; }
    [Symbol.iterator]() { return this.entries(); }
  }
  function pairs(flat) {
    const out = [];
    for (let i = 0; i + 1 < flat.length; i += 2) out.push([flat[i], flat[i + 1]]);
    return out;
  }
  function update(params) {
    const st = hidden.get(params);
    if (st.url) {
      const s = params.toString();
      setUrlParts(st.url, N.setUrlPart(hidden.get(st.url).href, 'search', s), true);
    }
  }
  const URL_PARTS = ['href', 'protocol', 'username', 'password', 'host', 'hostname', 'port', 'pathname', 'search', 'hash', 'origin'];
  function setUrlParts(url, parts, fromParams) {
    if (!parts) return;
    const st = hidden.get(url);
    URL_PARTS.forEach((k, i) => (st[k] = parts[i]));
    if (!fromParams && st.params) {
      hidden.get(st.params).list = pairs(N.formParse(st.search.replace(/^\?/, '')));
    }
  }
  class URL {
    constructor(url, base) {
      const parts = N.parseUrl(String(url), base === undefined ? undefined : String(base));
      if (!parts) throw new TypeError(`Failed to construct 'URL': Invalid URL`);
      hidden.set(this, {});
      setUrlParts(this, parts, false);
    }
    static canParse(url, base) { return N.parseUrl(String(url), base === undefined ? undefined : String(base)) !== null; }
    static parse(url, base) { try { return new URL(url, base); } catch (e) { return null; } }
    get searchParams() {
      const st = hidden.get(this);
      if (!st.params) {
        st.params = new URLSearchParams(st.search);
        hidden.get(st.params).url = this;
      }
      return st.params;
    }
    toString() { return hidden.get(this).href; }
    toJSON() { return hidden.get(this).href; }
  }
  for (const k of URL_PARTS) {
    const set = k === 'origin' ? undefined : function (v) {
      const parts = N.setUrlPart(hidden.get(this).href, k, String(v));
      if (parts === null && k === 'href') throw new TypeError(`Failed to set the 'href' property on 'URL': Invalid URL`);
      setUrlParts(this, parts, false);
    };
    getter(URL.prototype, k, function () { return hidden.get(this)[k]; }, set);
  }
  global('URL', URL);
  global('webkitURL', URL);
  global('URLSearchParams', URLSearchParams);
  URL.createObjectURL = () => { throw domError('Blob URLs are not supported.', 'NotSupportedError'); };
  URL.revokeObjectURL = () => {};

  // URLPattern (https://urlpattern.spec.whatwg.org/); the pattern is
  // compiled and matched natively (urlpattern.rs).
  const UP_COMPONENTS = ['protocol', 'username', 'password', 'hostname', 'port', 'pathname', 'search', 'hash'];
  const usv = (v) => `${v}`;
  const isDictLike = (v) => v === undefined || v === null || typeof v === 'object' || typeof v === 'function';
  // WebIDL `(USVString or URLPatternInit)`: [string] or [native array, dictionary copy].
  function patternInput(v) {
    if (!isDictLike(v)) return [usv(v), null];
    const native = new Array(9).fill(undefined);
    const copy = {};
    if (v !== undefined && v !== null) {
      // Dictionary members in lexicographic order.
      for (const k of ['baseURL', 'hash', 'hostname', 'password', 'pathname', 'port', 'protocol', 'search', 'username']) {
        const m = v[k];
        if (m === undefined) continue;
        const s = usv(m);
        copy[k] = s;
        native[k === 'baseURL' ? 8 : UP_COMPONENTS.indexOf(k)] = s;
      }
    }
    return [native, copy];
  }
  function patternOptions(o) {
    if (o === undefined || o === null) return false;
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError("Failed to construct 'URLPattern': The provided value is not of type 'URLPatternOptions'.");
    return !!o.ignoreCase;
  }
  class URLPattern {
    constructor(input = {}, baseURL = undefined, options = undefined) {
      if (arguments.length < 3 && isDictLike(baseURL)) {
        options = baseURL;
        baseURL = undefined;
      } else if (baseURL !== undefined) {
        baseURL = usv(baseURL);
      }
      const [native] = patternInput(input);
      const ignoreCase = patternOptions(options);
      const handle = N.upNew(native, baseURL, ignoreCase);
      hidden.set(this, { handle, parts: N.upGet(handle) });
    }
    test(input = {}, baseURL = undefined) {
      const st = hidden.get(this);
      if (!st || !st.handle) throw new TypeError('Illegal invocation');
      const [native] = patternInput(input);
      return N.upExec(st.handle, native, baseURL === undefined ? undefined : usv(baseURL)) !== null;
    }
    exec(input = {}, baseURL = undefined) {
      const st = hidden.get(this);
      if (!st || !st.handle) throw new TypeError('Illegal invocation');
      const [native, copy] = patternInput(input);
      const base = baseURL === undefined ? undefined : usv(baseURL);
      const r = N.upExec(st.handle, native, base);
      if (r === null) return null;
      const inputs = [copy === null ? native : copy];
      if (copy === null && base !== undefined) inputs.push(base);
      const result = { inputs };
      UP_COMPONENTS.forEach((c, i) => {
        const flat = r[i];
        const groups = {};
        for (let j = 1; j + 1 < flat.length; j += 2) groups[flat[j]] = flat[j + 1];
        result[c] = { input: flat[0], groups };
      });
      return result;
    }
    get hasRegExpGroups() {
      const st = hidden.get(this);
      if (!st || !st.handle) throw new TypeError('Illegal invocation');
      return st.parts[8];
    }
    generate(component, groups) {
      const st = hidden.get(this);
      if (!st || !st.handle) throw new TypeError('Illegal invocation');
      const flat = [];
      if (groups !== undefined && groups !== null) {
        for (const k of Object.keys(groups)) flat.push(k, usv(groups[k]));
      }
      return N.upGenerate(st.handle, usv(component), flat);
    }
    static compareComponent(component, left, right) {
      const l = hidden.get(left), r = hidden.get(right);
      if (!l || !l.handle || !r || !r.handle) throw new TypeError("Failed to execute 'compareComponent' on 'URLPattern': parameter is not of type 'URLPattern'.");
      return N.upCompare(usv(component), l.handle, r.handle);
    }
  }
  UP_COMPONENTS.forEach((c, i) => {
    getter(URLPattern.prototype, c, function () {
      const st = hidden.get(this);
      if (!st || !st.handle) throw new TypeError('Illegal invocation');
      return st.parts[i];
    });
  });
  Object.defineProperty(URLPattern.prototype, Symbol.toStringTag, { value: 'URLPattern', configurable: true });
  global('URLPattern', URLPattern);

  // ------------------------------------------------------------ encoding

  class TextEncoder {
    get encoding() { return 'utf-8'; }
    encode(s = '') { return new Uint8Array(N.encodeText(String(s))); }
    encodeInto(source, destination) {
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'encodeInto' on 'TextEncoder': 2 arguments required, but only ${arguments.length} present.`);
      if (!(destination instanceof Uint8Array)) throw new TypeError("Failed to execute 'encodeInto' on 'TextEncoder': parameter 2 is not of type 'Uint8Array'.");
      source = String(source);
      // (A code unit takes at most three bytes: no more of the text than fits.)
      const text = source.length > destination.length ? source.slice(0, destination.length) : source;
      let bytes = new Uint8Array(N.encodeText(text));
      let read = text.length;
      if (bytes.length > destination.length) {
        // Whole characters only.
        let end = destination.length;
        while (end > 0 && (bytes[end] & 0xc0) === 0x80) end--;
        bytes = bytes.subarray(0, end);
        read = N.decodeText(bytes.buffer, 0, end, 0, 0).length;
      }
      destination.set(bytes);
      return { read, written: bytes.length };
    }
  }
  // UTF-16 labels of the Encoding Standard (https://encoding.spec.whatwg.org/#names-and-labels).
  const utf16Labels = {
    'utf-16be': 'utf-16be', 'unicodefffe': 'utf-16be',
    'utf-16': 'utf-16le', 'utf-16le': 'utf-16le', 'csunicode': 'utf-16le', 'iso-10646-ucs-2': 'utf-16le',
    'ucs-2': 'utf-16le', 'unicode': 'utf-16le', 'unicodefeff': 'utf-16le',
  };
  class TextDecoder {
    constructor(label = 'utf-8', options = {}) {
      const l = String(label).trim().toLowerCase();
      const encoding = (l === 'utf-8' || l === 'utf8' || l === 'unicode-1-1-utf-8') ? 'utf-8' : utf16Labels[l];
      if (!encoding) {
        throw new RangeError(`Failed to construct 'TextDecoder': The encoding label provided ('${label}') is not supported.`);
      }
      hidden.set(this, { encoding, fatal: !!(options && options.fatal), ignoreBOM: !!(options && options.ignoreBOM), pending: null, started: false });
    }
    get encoding() { return hidden.get(this).encoding; }
    get fatal() { return hidden.get(this).fatal; }
    get ignoreBOM() { return hidden.get(this).ignoreBOM; }
    decode(input, options) {
      const st = hidden.get(this);
      let b;
      if (input === undefined) b = new Uint8Array(0);
      else if (ArrayBuffer.isView(input)) b = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
      else if (typeof input === 'object' && input !== null) b = new Uint8Array(input);
      else throw new TypeError("Failed to execute 'decode' on 'TextDecoder': parameter 1 is not of type 'ArrayBuffer' or 'ArrayBufferView'.");
      if (st.pending) {
        const all = new Uint8Array(st.pending.length + b.length);
        all.set(st.pending);
        all.set(b, st.pending.length);
        b = all;
        st.pending = null;
      }
      const stream = !!(options && options.stream);
      let n = b.length;
      if (stream) {
        // The start of a character stays for the next call.
        n -= st.encoding === 'utf-8' ? unfinishedUtf8(b) : unfinishedUtf16(b, st.encoding === 'utf-16le');
        if (n < b.length) st.pending = b.slice(n);
      }
      const kind = st.encoding === 'utf-8' ? 0 : st.encoding === 'utf-16le' ? 1 : 2;
      const s = N.decodeText(b.buffer, b.byteOffset, n, kind, (st.fatal ? 1 : 0) | (st.ignoreBOM || st.started ? 0 : 2));
      if (s === null) {
        st.pending = null;
        st.started = false;
        throw new TypeError('The encoded data was not valid.');
      }
      // (A byte order mark is only one at the start of a stream.)
      st.started = stream && (st.started || n > 0);
      return s;
    }
  }
  // How many bytes at the end of `b` start a character that is not whole.
  const unfinishedUtf8 = (b) => {
    for (let k = 1; k <= 3 && k <= b.length; k++) {
      const c = b[b.length - k];
      if ((c & 0xc0) === 0x80) continue;
      const need = c >= 0xf0 && c < 0xf5 ? 4 : c >= 0xe0 && c < 0xf0 ? 3 : c >= 0xc2 && c < 0xe0 ? 2 : 1;
      if (need <= k) return 0;
      // (Not after bytes that cannot follow: those are errors now.)
      if (k > 1) {
        const d = b[b.length - k + 1];
        if ((c === 0xe0 && d < 0xa0) || (c === 0xed && d > 0x9f) || (c === 0xf0 && d < 0x90) || (c === 0xf4 && d > 0x8f)) return 0;
      }
      return k;
    }
    return 0;
  };
  const unfinishedUtf16 = (b, le) => {
    const odd = b.length & 1;
    const high = b.length - odd >= 2 ? b[b.length - odd - (le ? 1 : 2)] : 0;
    return odd + ((high & 0xfc) === 0xd8 ? 2 : 0);
  };
  global('TextEncoder', TextEncoder);
  global('TextDecoder', TextDecoder);

  // ------------------------------------------------------------ fetch

  const normalizeName = (n) => {
    n = String(n);
    if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(n)) throw new TypeError(`Invalid header name: '${n}'`);
    return n.toLowerCase();
  };
  const normalizeValue = (v) => String(v).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
  class Headers {
    constructor(init) {
      hidden.set(this, { list: [], guard: 'none' });
      if (init === undefined || init === null) return;
      if (init instanceof Headers) {
        for (const [k, v] of hidden.get(init).list) this.append(k, v);
      } else if (typeof init === 'object' && typeof init[Symbol.iterator] === 'function') {
        for (const pair of init) {
          const p = Array.from(pair);
          if (p.length !== 2) throw new TypeError("Failed to construct 'Headers': Invalid value");
          this.append(p[0], p[1]);
        }
      } else if (typeof init === 'object') {
        for (const k of Object.keys(init)) this.append(k, init[k]);
      } else throw new TypeError("Failed to construct 'Headers': The provided value is not of type '(record<ByteString, ByteString> or sequence<sequence<ByteString>>)'.");
    }
    append(k, v) {
      const st = hidden.get(this);
      if (st.guard === 'immutable') throw new TypeError('Headers are immutable');
      st.list.push([normalizeName(k), normalizeValue(v)]);
    }
    delete(k) {
      const st = hidden.get(this);
      if (st.guard === 'immutable') throw new TypeError('Headers are immutable');
      k = normalizeName(k);
      st.list = st.list.filter((p) => p[0] !== k);
    }
    get(k) {
      k = normalizeName(k);
      const vals = hidden.get(this).list.filter((p) => p[0] === k).map((p) => p[1]);
      return vals.length ? vals.join(', ') : null;
    }
    getSetCookie() { return hidden.get(this).list.filter((p) => p[0] === 'set-cookie').map((p) => p[1]); }
    has(k) { k = normalizeName(k); return hidden.get(this).list.some((p) => p[0] === k); }
    set(k, v) {
      const st = hidden.get(this);
      if (st.guard === 'immutable') throw new TypeError('Headers are immutable');
      k = normalizeName(k);
      v = normalizeValue(v);
      const i = st.list.findIndex((p) => p[0] === k);
      if (i < 0) st.list.push([k, v]);
      else {
        st.list[i] = [k, v];
        st.list = st.list.filter((p, j) => j <= i || p[0] !== k);
      }
    }
    forEach(cb, thisArg) { for (const [k, v] of this) cb.call(thisArg, v, k, this); }
    *entries() {
      const names = [...new Set(hidden.get(this).list.map((p) => p[0]))].sort();
      for (const n of names) {
        if (n === 'set-cookie') for (const v of this.getSetCookie()) yield [n, v];
        else yield [n, this.get(n)];
      }
    }
    *keys() { for (const [k] of this.entries()) yield k; }
    *values() { for (const [, v] of this.entries()) yield v; }
    [Symbol.iterator]() { return this.entries(); }
  }
  const flattenHeaders = (h) => hidden.get(h).list.flat();

  function extractBody(body, headers) {
    if (body === undefined || body === null) return null;
    if (typeof body === 'string') {
      if (!headers.has('content-type')) headers.set('content-type', 'text/plain;charset=UTF-8');
      return body;
    }
    if (body instanceof URLSearchParams) {
      if (!headers.has('content-type')) headers.set('content-type', 'application/x-www-form-urlencoded;charset=UTF-8');
      return body.toString();
    }
    const formData = G.__rustomiumFormDataBody && G.__rustomiumFormDataBody(body);
    if (formData) {
      if (!headers.has('content-type')) headers.set('content-type', formData[0]);
      return formData[1];
    }
    if (body instanceof ArrayBuffer) return body.slice(0);
    if (ArrayBuffer.isView(body)) return body.buffer.slice(body.byteOffset, body.byteOffset + body.byteLength);
    // Blob and ReadableStream bodies are read when consumed (`readBody`).
    if (typeof G.Blob === 'function' && body instanceof G.Blob) {
      if (!headers.has('content-type') && body.type) headers.set('content-type', body.type);
      return { blob: body };
    }
    if (typeof G.ReadableStream === 'function' && body instanceof G.ReadableStream) {
      if (body.locked) throw new TypeError('Response body object should not be disturbed or locked');
      return { stream: body };
    }
    const s = String(body);
    if (!headers.has('content-type')) headers.set('content-type', 'text/plain;charset=UTF-8');
    return s;
  }
  function bodyText(b) {
    if (b === null) return '';
    if (typeof b === 'string') return b;
    return new TextDecoder().decode(b);
  }
  function bodyBuffer(b) {
    if (b === null) return new ArrayBuffer(0);
    if (typeof b === 'string') return new TextEncoder().encode(b).buffer;
    return b.slice(0);
  }
  // A Blob or ReadableStream body (see `extractBody`) as an ArrayBuffer;
  // other bodies as they are.
  const pendingBody = (b) => b !== null && typeof b === 'object' && (b.blob || b.stream);
  function readBody(b) {
    if (!pendingBody(b)) return Promise.resolve(b);
    if (b.blob) return b.blob.arrayBuffer();
    let reader;
    try {
      reader = b.stream.getReader();
    } catch (e) {
      return Promise.reject(new TypeError('Body has already been consumed.'));
    }
    const parts = [];
    let n = 0;
    const step = () => reader.read().then(({ value, done }) => {
      if (done) {
        const out = new Uint8Array(n);
        let o = 0;
        for (const p of parts) { out.set(p, o); o += p.length; }
        return out.buffer;
      }
      if (!(value instanceof Uint8Array)) throw new TypeError('Body stream chunks must be Uint8Array');
      parts.push(value);
      n += value.length;
      return step();
    });
    return step();
  }
  function consume(obj, kind, read = false) {
    const st = hidden.get(obj);
    // `bodyUsed` also covers a body stream read or locked by the page
    // (streams.js).
    if (!read && (st.used || obj.bodyUsed || (st.body && st.body.stream && st.body.stream.locked))) {
      return Promise.reject(new TypeError('Body has already been consumed.'));
    }
    if (pendingBody(st.body)) {
      st.used = true;
      const stream = st.body.stream;
      return readBody(st.body).then((buf) => {
        st.body = buf;
        // `body` stays the (now read) stream.
        if (stream) st.consumedStream = stream;
        st.used = false;
        return consume(obj, kind, true);
      }, (e) => {
        st.used = true;
        throw e;
      });
    }
    st.used = true;
    try {
      if (kind === 'text') return Promise.resolve(st.text !== undefined ? st.text : bodyText(st.body));
      if (kind === 'json') return Promise.resolve(JSON.parse(st.text !== undefined ? st.text : bodyText(st.body)));
      if (kind === 'arrayBuffer') return Promise.resolve(st.buffer !== undefined ? st.buffer.slice(0) : bodyBuffer(st.body));
      if (kind === 'bytes') return Promise.resolve(new Uint8Array(st.buffer !== undefined ? st.buffer.slice(0) : bodyBuffer(st.body)));
      if (kind === 'blob' && typeof G.Blob === 'function') {
        const bytes = st.buffer !== undefined ? st.buffer.slice(0) : bodyBuffer(st.body);
        const type = (st.headers && st.headers.get('content-type')) || '';
        return Promise.resolve(new G.Blob([bytes], { type }));
      }
    } catch (e) {
      return Promise.reject(e);
    }
    return Promise.reject(new TypeError(`Response.${kind}() is not supported yet.`));
  }
  const bodyMixin = (proto) => {
    getter(proto, 'bodyUsed', function () { return hidden.get(this).used; });
    // A body that is a stream (a streamed fetch() response, a Response or
    // Request made from a ReadableStream) is that stream; streams.js
    // gives buffered bodies a stream over their bytes.
    getter(proto, 'body', function () {
      const st = hidden.get(this);
      if (!st) return null;
      return st.body && st.body.stream ? st.body.stream : (st.consumedStream || null);
    });
    for (const kind of ['text', 'json', 'arrayBuffer', 'bytes', 'blob', 'formData']) {
      method(proto, kind, function () { return consume(this, kind); });
    }
  };

  const METHODS = ['DELETE', 'GET', 'HEAD', 'OPTIONS', 'POST', 'PUT', 'PATCH'];
  class Request {
    constructor(input, init = {}) {
      init = init || {};
      let st;
      if (input instanceof Request) {
        const o = hidden.get(input);
        st = Object.assign({}, o, { headers: new Headers(o.headers), used: false });
      } else {
        const url = N.resolve(String(input));
        if (url === null) throw new TypeError(`Failed to construct 'Request': Invalid URL '${input}'`);
        st = { url, method: 'GET', headers: new Headers(), body: null, mode: 'cors', credentials: 'same-origin',
          cache: 'default', redirect: 'follow', referrer: 'about:client', integrity: '', keepalive: false, signal: null, used: false };
      }
      if (init.method !== undefined) {
        const m = String(init.method);
        if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(m)) throw new TypeError(`'${m}' is not a valid HTTP method.`);
        st.method = METHODS.includes(m.toUpperCase()) ? m.toUpperCase() : m;
        if (/^(CONNECT|TRACE|TRACK)$/i.test(m)) throw new TypeError(`'${m}' HTTP method is unsupported.`);
      }
      if (init.headers !== undefined) st.headers = new Headers(init.headers);
      for (const k of ['mode', 'credentials', 'cache', 'redirect', 'integrity']) if (init[k] !== undefined) st[k] = String(init[k]);
      if (!['default', 'no-store', 'reload', 'no-cache', 'force-cache', 'only-if-cached'].includes(st.cache)) {
        throw new TypeError(`Failed to construct 'Request': The provided value '${st.cache}' is not a valid enum value of type RequestCache.`);
      }
      if (st.cache === 'only-if-cached' && st.mode !== 'same-origin') {
        throw new TypeError("Failed to construct 'Request': 'only-if-cached' can be set only with 'same-origin' mode");
      }
      if (st.mode === 'navigate') throw new TypeError("Cannot construct a Request with a RequestInit whose mode member is set as 'navigate'.");
      if (init.keepalive !== undefined) st.keepalive = !!init.keepalive;
      if (init.signal !== undefined) st.signal = init.signal;
      if (init.body !== undefined && init.body !== null) {
        if (st.method === 'GET' || st.method === 'HEAD') throw new TypeError('Request with GET/HEAD method cannot have body.');
        st.body = extractBody(init.body, st.headers);
      }
      hidden.set(this, st);
    }
    get url() { return hidden.get(this).url; }
    get method() { return hidden.get(this).method; }
    get headers() { return hidden.get(this).headers; }
    get mode() { return hidden.get(this).mode; }
    get credentials() { return hidden.get(this).credentials; }
    get cache() { return hidden.get(this).cache; }
    get redirect() { return hidden.get(this).redirect; }
    get referrer() { return hidden.get(this).referrer; }
    get integrity() { return hidden.get(this).integrity; }
    get keepalive() { return hidden.get(this).keepalive; }
    get destination() { return ''; }
    get signal() {
      const st = hidden.get(this);
      if (!st.signal) st.signal = new AbortController().signal;
      return st.signal;
    }
    clone() {
      if (hidden.get(this).used) throw new TypeError('Request body is already used');
      return new Request(this);
    }
  }
  bodyMixin(Request.prototype);

  class Response {
    constructor(body = null, init = {}) {
      init = init || {};
      const status = init.status === undefined ? 200 : init.status >>> 0;
      if (status < 200 || status > 599) throw new RangeError(`Failed to construct 'Response': The status provided (${status}) is outside the range [200, 599].`);
      const headers = new Headers(init.headers);
      const st = { status, statusText: init.statusText === undefined ? '' : String(init.statusText), headers,
        url: '', type: 'default', redirected: false, used: false, body: extractBody(body, headers) };
      hidden.set(this, st);
    }
    static error() {
      const r = new Response(null, { status: 200 });
      Object.assign(hidden.get(r), { status: 0, type: 'error' });
      hidden.get(r).headers = immutable(new Headers());
      return r;
    }
    static redirect(url, status = 302) {
      const u = N.resolve(String(url));
      if (u === null) throw new TypeError('Invalid URL');
      if (![301, 302, 303, 307, 308].includes(status)) throw new RangeError('Invalid status code');
      const r = new Response(null, { status, headers: { location: u } });
      return r;
    }
    static json(data, init = {}) {
      const text = JSON.stringify(data);
      const headers = new Headers(init.headers);
      if (!headers.has('content-type')) headers.set('content-type', 'application/json');
      return new Response(text, Object.assign({}, init, { headers }));
    }
    get status() { return hidden.get(this).status; }
    get ok() { const s = hidden.get(this).status; return s >= 200 && s < 300; }
    get statusText() { return hidden.get(this).statusText; }
    get headers() { return hidden.get(this).headers; }
    get url() { return hidden.get(this).url; }
    get type() { return hidden.get(this).type; }
    get redirected() { return hidden.get(this).redirected; }
    clone() {
      const st = hidden.get(this);
      if (st.used || this.bodyUsed || (st.body && st.body.stream && st.body.stream.locked)) {
        throw new TypeError('Response body is already used');
      }
      const r = Object.create(Response.prototype);
      let body = st.body;
      if (body && body.stream) {
        const [a, b] = body.stream.tee();
        st.body = { stream: a };
        body = { stream: b };
      }
      hidden.set(r, Object.assign({}, st, { headers: new Headers(st.headers), body }));
      return r;
    }
  }
  bodyMixin(Response.prototype);
  // Where an opaque response came from (for `N.swRespond`, not for scripts).
  N.setHook('opaqueSource', (r) => (hidden.get(r) || {}).source || '');
  function immutable(h) {
    hidden.get(h).guard = 'immutable';
    return h;
  }
  function responseFrom(r) {
    const res = Object.create(Response.prototype);
    const headers = new Headers();
    for (let i = 0; i + 1 < r.headers.length; i += 2) hidden.get(headers).list.push([r.headers[i].toLowerCase(), r.headers[i + 1]]);
    hidden.set(res, { status: r.status, statusText: r.statusText, headers: immutable(headers), url: r.url,
      type: r.type, redirected: r.redirected, used: false, body: null, text: r.text, buffer: r.buffer });
    return res;
  }
  const abortReason = (signal) =>
    signal.reason !== undefined ? signal.reason : domError('The operation was aborted.', 'AbortError');

  function fetch(input, init) {
    const beacon = N.isBeacon();
    return new Promise((resolve, reject) => {
      let req;
      try {
        req = new Request(input, init);
      } catch (e) {
        reject(e);
        return;
      }
      const st = hidden.get(req);
      if (beacon) st.beacon = true;
      const signal = st.signal;
      if (signal && signal.aborted) {
        reject(abortReason(signal));
        return;
      }
      if (pendingBody(st.body)) {
        readBody(st.body).then((buf) => { st.body = buf; resolve(fetch(req)); }, reject);
        return;
      }
      // The response body is a byte stream fed as the network delivers it
      // (netstream.rs). Flow control: the bytes the page took are
      // acknowledged when it asks for more (`pull` with an empty queue),
      // so a page that stops reading stops the network after the
      // embedder's window.
      let id = 0;
      let response = null; // set once the head arrived
      let controller = null;
      let finished = false; // the body ended, failed or was cancelled
      let unacked = 0;
      // With integrity metadata nothing of the response is shown before
      // the whole body arrived and matched: until then the response and
      // the chunks wait here.
      let held = st.integrity ? { response: null, chunks: [], size: 0 } : null;
      const stop = () => {
        finished = true;
        if (id) N.netStreamAbort(id);
        id = 0;
        if (signal) signal.removeEventListener('abort', onAbort);
      };
      // (Null-prototype source and strategy: what the page put on
      // Object.prototype does not affect the stream.)
      const body = new G.ReadableStream(Object.assign(Object.create(null), {
        type: 'bytes',
        start(c) { controller = c; },
        pull() {
          if (unacked && id && !finished) N.netStreamAck(id, unacked);
          unacked = 0;
        },
        // reader.cancel(), or the response was dropped by tee/pipe:
        // the request (and its connection) is cancelled.
        cancel() { stop(); },
      }), Object.create(null));
      const onAbort = () => {
        if (finished) return;
        const reason = abortReason(signal);
        stop();
        if (response === null) {
          reject(reason);
        } else {
          try { controller.error(reason); } catch (e) { /* closed meanwhile */ }
        }
      };
      const refuse = (error) => {
        stop();
        held = null;
        N.log('error', error);
        reject(new TypeError('Failed to fetch'));
      };
      id = N.netStream(st.method, st.url, flattenHeaders(st.headers), st.body, st.mode, st.credentials, st.cache,
        (kind, a, n) => {
          if (finished) return;
          switch (kind) {
            case 'head': {
              const headers = new Headers();
              for (let i = 0; i + 1 < a.headers.length; i += 2) hidden.get(headers).list.push([a.headers[i].toLowerCase(), a.headers[i + 1]]);
              const r = Object.create(Response.prototype);
              const nullBody = a.type === 'opaque' || a.type === 'opaqueredirect' || st.method === 'HEAD'
                || [101, 103, 204, 205, 304].includes(a.status);
              hidden.set(r, { status: a.status, statusText: a.statusText, headers: immutable(headers), url: a.url,
                type: a.type, redirected: a.redirected, used: false, body: nullBody ? null : { stream: body },
                source: a.source });
              if (held) {
                if (nullBody) refuse(N.integrityError(st.integrity, st.url, null));
                else held.response = r;
                return;
              }
              response = r;
              resolve(response);
              return;
            }
            case 'chunk':
              if (held) {
                held.chunks[held.chunks.length] = new Uint8Array(a);
                held.size += n;
                N.netStreamAck(id, n);
                return;
              }
              unacked += n;
              try { controller.enqueue(new Uint8Array(a)); } catch (e) { /* cancelled */ }
              return;
            case 'end':
              if (held) {
                const whole = new Uint8Array(held.size);
                let at = 0;
                for (let i = 0; i < held.chunks.length; i++) {
                  whole.set(held.chunks[i], at);
                  at += held.chunks[i].length;
                }
                const error = N.integrityError(st.integrity, st.url, whole.buffer);
                if (error !== undefined) {
                  refuse(error);
                  return;
                }
                response = held.response;
                held = null;
                if (at) controller.enqueue(whole);
                resolve(response);
              }
              finished = true;
              id = 0;
              if (signal) signal.removeEventListener('abort', onAbort);
              try { controller.close(); } catch (e) { /* cancelled */ }
              return;
            case 'error': {
              finished = true;
              id = 0;
              if (signal) signal.removeEventListener('abort', onAbort);
              N.log('error', `Failed to fetch ${st.url}: ${a}`);
              const err = new TypeError('Failed to fetch');
              if (response === null) reject(err);
              else {
                try { controller.error(err); } catch (e) { /* closed meanwhile */ }
              }
              return;
            }
            default:
          }
        }, 'body', '', st.integrity, st.keepalive, st.beacon ? 'beacon' : 'fetch');
      if (signal) signal.addEventListener('abort', onAbort);
    });
  }
  global('Headers', Headers);
  global('Request', Request);
  global('Response', Response);
  global('fetch', fetch);

  // WebAssembly Web API: compileStreaming / instantiateStreaming. The
  // response's bytes are compiled once the body is complete.
  if (typeof G.WebAssembly === 'object' && G.WebAssembly !== null) {
    const W = G.WebAssembly;
    const compile = W.compile;
    const instantiate = W.instantiate;
    const wasmBytes = (source) => Promise.resolve(source).then((r) => {
      if (!(r instanceof Response)) {
        throw new TypeError("WebAssembly: the argument must be a Response or a Promise for a Response");
      }
      const mime = r.headers.get('content-type');
      if (mime === null || mime.replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '').toLowerCase() !== 'application/wasm') {
        throw new TypeError("WebAssembly: incorrect response MIME type, expected 'application/wasm'");
      }
      if (r.type !== 'basic' && r.type !== 'cors' && r.type !== 'default') {
        throw new TypeError('WebAssembly: the response is not CORS-same-origin');
      }
      if (!r.ok) throw new TypeError(`WebAssembly: HTTP status code ${r.status} is not ok`);
      if (r.bodyUsed) throw new TypeError('WebAssembly: the response body has already been used');
      return r.arrayBuffer();
    });
    method(W, 'compileStreaming', {
      compileStreaming(source) { return wasmBytes(source).then((b) => compile(b)); },
    }.compileStreaming);
    method(W, 'instantiateStreaming', {
      instantiateStreaming(source, importObject) {
        return wasmBytes(source).then((b) => instantiate(b, importObject));
      },
    }.instantiateStreaming);
  }

  // ------------------------------------------------------------ XMLHttpRequest

  function eventHandlers(proto, names) {
    for (const n of names) {
      getter(proto, 'on' + n, function () {
        const h = hidden.get(this).handlers;
        return h[n] === undefined ? null : h[n];
      }, function (v) {
        const h = hidden.get(this).handlers;
        if (!(n in h)) {
          this.addEventListener(n, (e) => {
            const f = h[n];
            if (typeof f === 'function' && f.call(this, e) === false) e.preventDefault();
          });
        }
        h[n] = typeof v === 'function' ? v : null;
      });
    }
  }
  class ProgressEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      hidden.set(this, { lengthComputable: !!init.lengthComputable, loaded: +init.loaded || 0, total: +init.total || 0 });
    }
    get lengthComputable() { return hidden.get(this).lengthComputable; }
    get loaded() { return hidden.get(this).loaded; }
    get total() { return hidden.get(this).total; }
  }
  global('ProgressEvent', ProgressEvent);
  const XHR_EVENTS = ['loadstart', 'progress', 'abort', 'error', 'load', 'timeout', 'loadend'];
  class XMLHttpRequestEventTarget extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
      hidden.set(this, { handlers: {} });
    }
  }
  eventHandlers(XMLHttpRequestEventTarget.prototype, XHR_EVENTS);
  class XMLHttpRequestUpload extends XMLHttpRequestEventTarget {}
  const FORBIDDEN_HEADERS = /^(accept-charset|accept-encoding|access-control-request-headers|access-control-request-method|connection|content-length|cookie|cookie2|date|dnt|expect|host|keep-alive|origin|referer|set-cookie|te|trailer|transfer-encoding|upgrade|via|proxy-.*|sec-.*)$/i;
  class XMLHttpRequest extends XMLHttpRequestEventTarget {
    constructor() {
      super(TOKEN);
      Object.assign(hidden.get(this), {
        readyState: 0, method: 'GET', url: '', async: true, headers: [], status: 0, statusText: '',
        responseHeaders: [], text: '', buffer: null, responseType: '', responseURL: '', sent: false,
        id: 0, upload: new XMLHttpRequestUpload(TOKEN), timeout: 0, withCredentials: false, mime: null,
        error: false, timer: 0, json: undefined,
      });
    }
    get readyState() { return hidden.get(this).readyState; }
    get status() { return hidden.get(this).status; }
    get statusText() { return hidden.get(this).statusText; }
    get responseURL() { return hidden.get(this).responseURL; }
    get upload() { return hidden.get(this).upload; }
    get timeout() { return hidden.get(this).timeout; }
    set timeout(v) { hidden.get(this).timeout = v >>> 0; }
    get withCredentials() { return hidden.get(this).withCredentials; }
    set withCredentials(v) { hidden.get(this).withCredentials = !!v; }
    get responseType() { return hidden.get(this).responseType; }
    set responseType(v) {
      v = String(v);
      if (['', 'arraybuffer', 'blob', 'document', 'json', 'text'].includes(v)) hidden.get(this).responseType = v;
    }
    get responseText() {
      const st = hidden.get(this);
      if (st.responseType !== '' && st.responseType !== 'text') throw domError("The value is only accessible if the object's 'responseType' is '' or 'text'.", 'InvalidStateError');
      return st.readyState >= 3 ? st.text : '';
    }
    get responseXML() {
      const st = hidden.get(this);
      if (st.readyState !== 4 || st.error) return null;
      try { return new DOMParser().parseFromString(st.text, 'text/html'); } catch (e) { return null; }
    }
    get response() {
      const st = hidden.get(this);
      switch (st.responseType) {
        case '':
        case 'text':
          return st.readyState >= 3 ? st.text : '';
        case 'json':
          if (st.readyState !== 4 || st.error) return null;
          if (st.json === undefined) {
            try { st.json = JSON.parse(st.text); } catch (e) { st.json = null; }
          }
          return st.json;
        case 'arraybuffer':
          return st.readyState === 4 && !st.error ? st.buffer : null;
        case 'document':
          return this.responseXML;
        case 'blob': {
          if (st.readyState !== 4 || st.error || typeof G.Blob !== 'function') return null;
          if (st.blob === undefined) {
            const h = st.responseHeaders.find((p) => p[0].toLowerCase() === 'content-type');
            st.blob = new G.Blob([st.buffer || new ArrayBuffer(0)], { type: h ? h[1] : '' });
          }
          return st.blob;
        }
        default:
          return null;
      }
    }
    open(method, url, async = true, user, password) {
      const st = hidden.get(this);
      method = String(method);
      if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(method)) throw domError(`'${method}' is not a valid HTTP method.`, 'SyntaxError');
      if (/^(CONNECT|TRACE|TRACK)$/i.test(method)) throw domError(`'${method}' HTTP method is unsupported.`, 'SecurityError');
      const resolved = N.resolve(String(url));
      if (resolved === null) throw domError(`Invalid URL '${url}'`, 'SyntaxError');
      if (st.id) N.netAbort(st.id);
      Object.assign(st, {
        method: METHODS.includes(method.toUpperCase()) ? method.toUpperCase() : method,
        url: resolved, async: !!async, headers: [], sent: false, status: 0, statusText: '',
        responseHeaders: [], text: '', buffer: null, responseURL: '', error: false, id: 0, json: undefined, blob: undefined,
      });
      this._state(1);
    }
    setRequestHeader(name, value) {
      const st = hidden.get(this);
      if (st.readyState !== 1 || st.sent) throw domError("The object's state must be OPENED.", 'InvalidStateError');
      name = normalizeName(name);
      value = normalizeValue(value);
      if (FORBIDDEN_HEADERS.test(name)) return;
      const existing = st.headers.find((p) => p[0] === name);
      if (existing) existing[1] += ', ' + value;
      else st.headers.push([name, value]);
    }
    overrideMimeType(m) { hidden.get(this).mime = String(m); }
    getResponseHeader(name) {
      const st = hidden.get(this);
      if (st.readyState < 2 || st.error) return null;
      name = String(name).toLowerCase();
      const vals = st.responseHeaders.filter((p) => p[0] === name).map((p) => p[1]);
      return vals.length ? vals.join(', ') : null;
    }
    getAllResponseHeaders() {
      const st = hidden.get(this);
      if (st.readyState < 2 || st.error) return '';
      const names = [...new Set(st.responseHeaders.map((p) => p[0]))].sort();
      return names.map((n) => `${n}: ${this.getResponseHeader(n)}\r\n`).join('');
    }
    send(body = null) {
      const st = hidden.get(this);
      if (st.readyState !== 1 || st.sent) throw domError("The object's state must be OPENED.", 'InvalidStateError');
      const headers = new Headers(st.headers);
      let payload = null;
      if (st.method !== 'GET' && st.method !== 'HEAD' && body !== null && body !== undefined) {
        if (typeof G.Document === 'function' && body instanceof G.Document) payload = new XMLSerializerLite().serializeToString(body);
        else payload = extractBody(body, headers);
      }
      st.sent = true;
      const credentials = st.withCredentials ? 'include' : 'same-origin';
      if (!st.async) {
        const r = N.netSync(st.method, st.url, flattenHeaders(headers), payload, 'cors', credentials);
        if (typeof r === 'string') {
          this._fail('error', r);
          throw domError(`Failed to execute 'send' on 'XMLHttpRequest': Failed to load '${st.url}'.`, 'NetworkError');
        }
        this._complete(r);
        return;
      }
      this._fire('loadstart', 0, 0);
      if (payload !== null) {
        hidden.get(st.upload).used = true;
      }
      st.id = N.net(st.method, st.url, flattenHeaders(headers), payload, 'cors', credentials, (err, r) => {
        st.id = 0;
        if (st.timer) clearTimeout(st.timer);
        if (err !== null) {
          N.log('error', `XMLHttpRequest cannot load ${st.url}: ${err}`);
          this._fail('error');
          return;
        }
        this._complete(r);
      });
      if (st.timeout > 0) {
        st.timer = setTimeout(() => {
          if (!st.id) return;
          N.netAbort(st.id);
          st.id = 0;
          this._fail('timeout');
        }, st.timeout);
      }
    }
    abort() {
      const st = hidden.get(this);
      if (st.id) {
        N.netAbort(st.id);
        st.id = 0;
        this._fail('abort');
      }
      if (st.readyState === 4) {
        st.readyState = 0;
      }
    }
    _state(n) {
      hidden.get(this).readyState = n;
      N.dispatch(this, trusted(new Event('readystatechange')));
    }
    _fire(type, loaded, total) {
      N.dispatch(this, trusted(new ProgressEvent(type, { lengthComputable: total > 0, loaded, total })));
    }
    _complete(r) {
      const st = hidden.get(this);
      st.status = r.status;
      st.statusText = r.statusText;
      st.responseURL = r.url;
      st.responseHeaders = [];
      for (let i = 0; i + 1 < r.headers.length; i += 2) st.responseHeaders.push([r.headers[i].toLowerCase(), r.headers[i + 1]]);
      this._state(2);
      st.text = r.text;
      st.buffer = r.buffer;
      const n = r.buffer.byteLength;
      this._state(3);
      this._fire('progress', n, n);
      st.sent = false;
      this._state(4);
      this._fire('load', n, n);
      this._fire('loadend', n, n);
    }
    _fail(type) {
      const st = hidden.get(this);
      st.error = true;
      st.status = 0;
      st.statusText = '';
      st.text = '';
      st.responseHeaders = [];
      st.sent = false;
      this._state(4);
      this._fire(type, 0, 0);
      this._fire('loadend', 0, 0);
    }
  }
  for (const k of ['_state', '_fire', '_complete', '_fail']) {
    Object.defineProperty(XMLHttpRequest.prototype, k, { enumerable: false });
  }
  eventHandlers(XMLHttpRequest.prototype, ['readystatechange']);
  ['UNSENT', 'OPENED', 'HEADERS_RECEIVED', 'LOADING', 'DONE'].forEach((k, i) => {
    Object.defineProperty(XMLHttpRequest, k, { value: i, enumerable: true });
    Object.defineProperty(XMLHttpRequest.prototype, k, { value: i, enumerable: true });
  });
  class XMLSerializerLite {
    serializeToString(node) {
      if (node.nodeType === 9) return node.documentElement ? node.documentElement.outerHTML : '';
      return node.outerHTML !== undefined ? node.outerHTML : node.textContent;
    }
  }
  if (!G.XMLSerializer) global('XMLSerializer', XMLSerializerLite);
  global('XMLHttpRequestEventTarget', XMLHttpRequestEventTarget);
  global('XMLHttpRequestUpload', XMLHttpRequestUpload);
  global('XMLHttpRequest', XMLHttpRequest);

  // ------------------------------------------------------------ session history, History and the Navigation API

  // The session history of this window's navigable as the HTML standard
  // keeps it (https://html.spec.whatwg.org/multipage/nav-history-apis.html):
  // a list of entries (`she`: url, key, id, doc (the document they belong
  // to), origin, state (classic history state), navState (Navigation API
  // state)) and the index of the active one. Same-document navigations
  // (fragments, pushState/replaceState, intercepted navigations, traversals
  // between this document's entries) happen here; cross-document ones are
  // handed back to the user agent (navigation.rs) after the `navigate`
  // event. The list is stored per navigable (N.navSetSession) so the next
  // document of a frame continues it.
  const navId = () => {
    const r = () => Math.floor(Math.random() * 0x100000000).toString(16).padStart(8, '0');
    const s = r() + r() + r() + r();
    return `${s.slice(0, 8)}-${s.slice(8, 12)}-4${s.slice(13, 16)}-a${s.slice(17, 20)}-${s.slice(20, 32)}`;
  };
  const DOC_ID = navId();
  const NONE = {};
  const stripFragment = (u) => { const i = u.indexOf('#'); return i < 0 ? u : u.slice(0, i); };
  const fragmentOf = (u) => { const i = u.indexOf('#'); return i < 0 ? null : u.slice(i + 1); };
  const originOf = (u) => { try { return new URL(u).origin; } catch (e) { return 'null'; } };
  const navSerialize = (v) => (v === undefined ? undefined : G.structuredClone ? G.structuredClone(v) : v);
  const navDeserialize = (v) => {
    if (v === undefined || v === null) return v;
    try { return G.structuredClone ? G.structuredClone(v) : v; } catch (e) { return v; }
  };
  const navActive = () => N.navState()[0];
  const navIsTop = () => N.navState()[1];
  let S = null;
  let navDisabled = false;
  let initialBlank = false;
  let historyState = null;
  let scrollRestoration = 'auto';
  let navActivation = null;
  const NAV = {
    ongoingEvent: null, focusChanged: false, suppressScroll: false,
    ongoingTracker: null, upcomingNonTraverse: null, upcomingTraverse: new Map(),
    transition: null,
  };
  const newEntry = (url, extra) => Object.assign({
    url, key: navId(), id: navId(), doc: DOC_ID, origin: originOf(url), state: null, navState: undefined,
  }, extra);
  // Like other browsers, a navigable keeps at most MAX_SESSION_ENTRIES
  // entries: a push past the limit drops the oldest. (Unbounded, every
  // same-document navigation, which saves and walks the whole list, got
  // slower as a page kept changing location.hash.)
  const MAX_SESSION_ENTRIES = 50;
  function trimSession() {
    const extra = S.list.length - MAX_SESSION_ENTRIES;
    if (extra > 0) {
      S.list.splice(0, extra);
      S.active -= extra;
    }
  }
  // The JSON of each entry as navSave last wrote it (entries are saved on
  // every same-document navigation; an entry whose state changes in place
  // is dropped from here).
  const savedEntryJson = new WeakMap();
  const navPlain = (v) => {
    try { return v === undefined ? undefined : JSON.parse(JSON.stringify(v)); } catch (e) { return undefined; }
  };
  function entryJson(e) {
    let j = savedEntryJson.get(e);
    if (j === undefined) {
      j = JSON.stringify({
        url: e.url, key: e.key, id: e.id, doc: e.doc, origin: e.origin, state: navPlain(e.state), navState: navPlain(e.navState),
      });
      savedEntryJson.set(e, j);
    }
    return j;
  }
  function setEntryNavState(she, navState) {
    she.navState = navState;
    savedEntryJson.delete(she);
  }
  // The top-level window's current entry, as the user agent last heard of
  // it: it keeps it for the next document of the tab (N.navSession).
  let reportedEntry = null;
  function navSave() {
    if (!S) return;
    if (navIsTop()) {
      const j = entryJson(S.list[S.active]);
      if (j !== reportedEntry) {
        reportedEntry = j;
        N.navReport(j);
      }
    }
    let pending = S.pending || null;
    if (pending) pending = Object.assign({}, pending, { navState: navPlain(pending.navState) });
    try {
      const list = S.list.map(entryJson).join(',');
      N.navSetSession(`{"list":[${list}],"active":${S.active},"pending":${JSON.stringify(pending)}}`);
    } catch (e) { /* unserializable */ }
  }
  // The tab's history as the user agent hands it to a new top-level
  // document: `entries` ({ url (empty: another origin's), doc, data (what
  // N.navReport got) }), the index of the one that was `active`, and how
  // this document came (`step`; `index`: the entry traversed to).
  function sessionFromSeed(seed) {
    const list = seed.entries.map((e) => {
      let d = null;
      try { d = e.data ? JSON.parse(e.data) : null; } catch (err) { d = null; }
      const extra = { doc: `b${e.doc}` };
      if (d && typeof d === 'object') {
        extra.key = `${d.key}`;
        extra.id = `${d.id}`;
        extra.state = d.state === undefined ? null : d.state;
        extra.navState = d.navState;
      }
      return newEntry(e.url, extra);
    });
    return { list, active: seed.active, pending: { type: seed.step, url: N.navUrl(), index: seed.index } };
  }
  function ensureNav() {
    if (S) return;
    const url = N.navUrl();
    let stored = null;
    try { const raw = N.navSession(); stored = raw ? JSON.parse(raw) : null; if (stored && stored.seed) stored = sessionFromSeed(stored); } catch (e) { stored = null; }
    initialBlank = url === 'about:blank' && !(stored && stored.list && stored.list.length);
    navDisabled = url === 'about:blank' || originOf(url) === 'null';
    let type = 'push';
    let from = null;
    if (!stored || !stored.list || !stored.list.length || !(stored.active >= 0 && stored.active < stored.list.length)) {
      S = { list: [newEntry(url)], active: 0 };
    } else {
      S = { list: stored.list, active: stored.active };
      const pending = stored.pending;
      const prev = S.list[S.active];
      if (pending && stripFragment(pending.url) === stripFragment(url)) type = pending.type;
      else if (prev.url === 'about:blank') type = 'replace';
      if (type === 'traverse') {
        const i = pending.index === undefined ? S.list.findIndex((e) => e.key === pending.key) : pending.index;
        if (!(i >= 0 && i < S.list.length)) type = 'push';
        else {
          const old = S.list[i].doc;
          for (const e of S.list) if (e.doc === old) e.doc = DOC_ID;
          S.list[i].url = url;
          S.list[i].origin = originOf(url);
          S.active = i;
        }
      }
      if (type === 'reload') {
        const old = prev.doc;
        for (const e of S.list) if (e.doc === old) e.doc = DOC_ID;
        prev.url = url;
        prev.origin = originOf(url);
      } else if (type === 'replace') {
        S.list[S.active] = newEntry(url, { key: prev.key, navState: pending ? pending.navState : undefined });
      } else if (type === 'push') {
        S.list.splice(S.active + 1);
        S.list.push(newEntry(url, { navState: pending && pending.type === 'push' ? pending.navState : undefined }));
        S.active++;
        trimSession();
      }
      if (prev.url !== 'about:blank' && prev.origin === originOf(url) && (prev !== S.list[S.active] || type === 'reload')) from = prev;
      if (type === 'traverse' || type === 'reload') historyState = navDeserialize(S.list[S.active].state);
    }
    if (!navDisabled) navActivation = { from, type, entry: S.list[S.active] };
    navSave();
  }
  // The contiguous same-origin entries around the active one.
  function apiRange() {
    const o = S.list[S.active].origin;
    let a = S.active, b = S.active;
    while (a > 0 && S.list[a - 1].origin === o) a--;
    while (b < S.list.length - 1 && S.list[b + 1].origin === o) b++;
    return [a, b];
  }
  function apiShes() {
    ensureNav();
    if (navDisabled || !navActive()) return [];
    const [a, b] = apiRange();
    return S.list.slice(a, b + 1);
  }
  const nheMap = new WeakMap();
  function nheFor(she) {
    let n = nheMap.get(she);
    if (!n) {
      n = new NavigationHistoryEntry(TOKEN, she);
      nheMap.set(she, n);
    }
    return n;
  }
  const apiEntries = () => apiShes().map(nheFor);
  function currentNHE() {
    ensureNav();
    if (navDisabled || !navActive()) return null;
    return nheFor(S.list[S.active]);
  }
  const navFire = (target, e) => N.dispatch(target, trusted(e));

  class NavigationHistoryEntry extends EventTarget {
    constructor(token, she) {
      if (token !== TOKEN) illegal();
      super();
      hidden.set(this, { she, handlers: {} });
    }
    get url() {
      if (!navActive()) return null;
      return hidden.get(this).she.url;
    }
    get key() { return navActive() ? hidden.get(this).she.key : ''; }
    get id() { return navActive() ? hidden.get(this).she.id : ''; }
    get index() {
      if (!navActive() || navDisabled) return -1;
      const she = hidden.get(this).she;
      const [a, b] = apiRange();
      const i = S.list.indexOf(she);
      return i >= a && i <= b ? i - a : -1;
    }
    get sameDocument() { return navActive() && hidden.get(this).she.doc === DOC_ID; }
    getState() {
      if (!navActive()) return undefined;
      return navDeserialize(hidden.get(this).she.navState);
    }
  }
  eventHandlers(NavigationHistoryEntry.prototype, ['dispose']);

  class NavigationDestination {
    constructor(token, d) {
      if (token !== TOKEN) illegal();
      hidden.set(this, d);
    }
    get url() { return hidden.get(this).url; }
    get key() { return hidden.get(this).key; }
    get id() { return hidden.get(this).id; }
    get index() { return hidden.get(this).index; }
    get sameDocument() { return hidden.get(this).sameDocument; }
    getState() { return navDeserialize(hidden.get(this).state); }
  }
  const destinationFor = (url, sameDocument, state) =>
    new NavigationDestination(TOKEN, { url, key: '', id: '', index: -1, sameDocument, state, she: null });
  function destinationForEntry(she) {
    const list = apiShes();
    const i = list.indexOf(she);
    return new NavigationDestination(TOKEN, {
      url: she.url, key: she.key, id: she.id, index: i, sameDocument: she.doc === DOC_ID, state: she.navState, she,
    });
  }

  class NavigationTransition {
    constructor(token, navigationType, from, to) {
      if (token !== TOKEN) illegal();
      const finished = settle(), committed = settle();
      finished.promise.catch(() => {});
      committed.promise.catch(() => {});
      hidden.set(this, { navigationType, from, to, finished, committed });
    }
    get navigationType() { return hidden.get(this).navigationType; }
    get from() { return hidden.get(this).from; }
    get to() { return hidden.get(this).to; }
    get finished() { return hidden.get(this).finished.promise; }
    get committed() { return hidden.get(this).committed.promise; }
  }

  class NavigationActivation {
    constructor(token, a) {
      if (token !== TOKEN) illegal();
      hidden.set(this, a);
    }
    get entry() { return navActive() ? nheFor(hidden.get(this).entry) : null; }
    get from() { const f = hidden.get(this).from; return f && navActive() ? nheFor(f) : null; }
    get navigationType() { return hidden.get(this).type; }
  }

  // The argument of a `precommitHandler`: redirect() changes the URL a
  // push/replace navigation commits to.
  class NavigationPrecommitController {
    constructor(token, e) {
      if (token !== TOKEN) illegal();
      hidden.set(this, { e });
    }
    redirect(url, options = {}) {
      const st = hidden.get(hidden.get(this).e);
      if (st.interception !== 'intercepted') throw domError("Failed to execute 'redirect' on 'NavigationPrecommitController': The navigation was already committed.", 'InvalidStateError');
      if (st.navigationType !== 'push' && st.navigationType !== 'replace') throw domError("Failed to execute 'redirect' on 'NavigationPrecommitController': Only push and replace navigations can be redirected.", 'InvalidStateError');
      let abs;
      try { abs = new URL(`${url}`, G.document && G.document.baseURI ? G.document.baseURI : N.navUrl()).href; } catch (x) {
        throw domError(`Failed to execute 'redirect' on 'NavigationPrecommitController': Invalid URL '${url}'.`, 'SyntaxError');
      }
      if (!canRewriteUrl(N.navUrl(), abs)) throw domError("Failed to execute 'redirect' on 'NavigationPrecommitController': The URL cannot be rewritten.", 'SecurityError');
      const dd = hidden.get(st.destination);
      dd.url = abs;
      if (options && options.state !== undefined) dd.state = navSerialize(options.state);
      if (options && 'info' in options) st.info = options.info;
    }
  }
  const NAVIGATION_TYPES = ['push', 'replace', 'reload', 'traverse'];
  class NavigateEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'NavigateEvent': 2 arguments required, but only " + arguments.length + ' present.');
      if (init === null || (typeof init !== 'object' && typeof init !== 'function')) throw new TypeError("Failed to construct 'NavigateEvent': The provided value is not of type 'NavigateEventInit'.");
      const destination = init.destination;
      if (!(destination instanceof NavigationDestination)) throw new TypeError("Failed to construct 'NavigateEvent': Failed to read the 'destination' property from 'NavigateEventInit': Required member is undefined or not a NavigationDestination.");
      const signal = init.signal;
      if (!(signal instanceof AbortSignal)) throw new TypeError("Failed to construct 'NavigateEvent': Failed to read the 'signal' property from 'NavigateEventInit': Required member is undefined or not an AbortSignal.");
      const navigationType = init.navigationType === undefined ? 'push' : `${init.navigationType}`;
      if (!NAVIGATION_TYPES.includes(navigationType)) throw new TypeError(`Failed to construct 'NavigateEvent': The provided value '${navigationType}' is not a valid enum value of type NavigationType.`);
      const formData = init.formData === undefined || init.formData === null ? null : init.formData;
      if (formData !== null && !(G.FormData && formData instanceof G.FormData)) throw new TypeError("Failed to construct 'NavigateEvent': The 'formData' member is not of type 'FormData'.");
      const sourceElement = init.sourceElement === undefined || init.sourceElement === null ? null : init.sourceElement;
      if (sourceElement !== null && !(sourceElement instanceof G.Element)) throw new TypeError("Failed to construct 'NavigateEvent': The 'sourceElement' member is not of type 'Element'.");
      super(type, init);
      hidden.set(this, {
        navigationType, destination, signal, formData, sourceElement,
        canIntercept: !!init.canIntercept,
        userInitiated: !!init.userInitiated,
        hashChange: !!init.hashChange,
        downloadRequest: init.downloadRequest === undefined || init.downloadRequest === null ? null : `${init.downloadRequest}`,
        info: init.info,
        hasUAVisualTransition: !!init.hasUAVisualTransition,
        interception: 'none', handlers: [], precommit: [], focusReset: null, scroll: null, abortController: null,
      });
    }
    get navigationType() { return hidden.get(this).navigationType; }
    get destination() { return hidden.get(this).destination; }
    get canIntercept() { return hidden.get(this).canIntercept; }
    get userInitiated() { return hidden.get(this).userInitiated; }
    get hashChange() { return hidden.get(this).hashChange; }
    get signal() { return hidden.get(this).signal; }
    get formData() { return hidden.get(this).formData; }
    get downloadRequest() { return hidden.get(this).downloadRequest; }
    get info() { return hidden.get(this).info; }
    get hasUAVisualTransition() { return hidden.get(this).hasUAVisualTransition; }
    get sourceElement() { return hidden.get(this).sourceElement; }
    intercept(options = {}) {
      const st = hidden.get(this);
      navigateEventChecks(this);
      if (!st.canIntercept) throw domError("Failed to execute 'intercept' on 'NavigateEvent': A navigation with URL '" + st.destination.url + "' cannot be intercepted by in a window with origin '" + originOf(N.navUrl()) + "'.", 'SecurityError');
      if (this.eventPhase === 0) throw domError("Failed to execute 'intercept' on 'NavigateEvent': intercept() may only be called while the navigate event is being dispatched.", 'InvalidStateError');
      if (options === null || options === undefined) options = {};
      const handler = options.handler;
      if (handler !== undefined && typeof handler !== 'function') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The 'handler' member is not a function.");
      const precommit = options.precommitHandler;
      if (precommit !== undefined && typeof precommit !== 'function') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': The 'precommitHandler' member is not a function.");
      if (typeof precommit === 'function' && !this.cancelable) throw domError("Failed to execute 'intercept' on 'NavigateEvent': A precommitHandler may only be used on cancelable navigations.", 'InvalidStateError');
      const focusReset = options.focusReset;
      if (focusReset !== undefined && focusReset !== 'after-transition' && focusReset !== 'manual') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': Invalid focusReset value.");
      const scroll = options.scroll;
      if (scroll !== undefined && scroll !== 'after-transition' && scroll !== 'manual') throw new TypeError("Failed to execute 'intercept' on 'NavigateEvent': Invalid scroll value.");
      st.interception = 'intercepted';
      if (typeof handler === 'function') st.handlers.push(handler);
      if (typeof precommit === 'function') st.precommit.push(precommit);
      if (focusReset !== undefined) st.focusReset = focusReset;
      if (scroll !== undefined) st.scroll = scroll;
    }
    scroll() {
      const st = hidden.get(this);
      navigateEventChecks(this);
      if (st.interception !== 'committed') throw domError("Failed to execute 'scroll' on 'NavigateEvent': scroll() may only be called after the navigation was committed.", 'InvalidStateError');
      processScrollBehavior(this);
    }
  }
  function navigateEventChecks(e) {
    if (!navActive()) throw domError('The document is not fully active.', 'InvalidStateError');
    if (!e.isTrusted) throw domError('Cannot intercept or scroll a synthetic navigate event.', 'SecurityError');
    if (e.defaultPrevented) throw domError('The navigate event was canceled.', 'InvalidStateError');
  }
  function processScrollBehavior(e) {
    const st = hidden.get(e);
    st.interception = 'scrolled';
    if (st.navigationType === 'traverse' || st.navigationType === 'reload') return;
    const frag = fragmentOf(st.destination.url);
    scrollToFragment(frag);
  }
  function scrollToFragment(frag) {
    const d = G.document;
    if (!d) return;
    if (frag === null) return;
    let decoded = frag;
    try { decoded = decodeURIComponent(frag); } catch (e) { /* keep */ }
    const el = frag === '' ? null : d.getElementById(frag) || d.getElementById(decoded) ||
      (d.getElementsByName ? Array.from(d.getElementsByName(decoded)).find((a) => a.localName === 'a') : null);
    if (el && el.scrollIntoView) el.scrollIntoView();
    else if ((frag === '' || decoded.toLowerCase() === 'top') && G.scrollTo) G.scrollTo(0, 0);
  }
  function finishNavigateEvent(e, didFulfill) {
    const st = hidden.get(e);
    if (st.interception === 'none' || st.interception === 'finished') return;
    if (!NAV.focusChanged && st.focusReset !== 'manual') {
      const d = G.document;
      const ae = d && d.activeElement;
      if (ae && ae !== d.body && ae !== d.documentElement && typeof ae.blur === 'function') ae.blur();
    }
    if (didFulfill && st.interception === 'committed' && st.scroll !== 'manual') processScrollBehavior(e);
    st.interception = 'finished';
  }
  class NavigationCurrentEntryChangeEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'NavigationCurrentEntryChangeEvent': 2 arguments required.");
      if (init === null || typeof init !== 'object') throw new TypeError("Failed to construct 'NavigationCurrentEntryChangeEvent': The provided value is not of type 'NavigationCurrentEntryChangeEventInit'.");
      const from = init.from;
      if (!(from instanceof NavigationHistoryEntry)) throw new TypeError("Failed to construct 'NavigationCurrentEntryChangeEvent': Failed to read the 'from' property from 'NavigationCurrentEntryChangeEventInit': Required member is undefined.");
      let navigationType = init.navigationType === undefined || init.navigationType === null ? null : `${init.navigationType}`;
      if (navigationType !== null && !NAVIGATION_TYPES.includes(navigationType)) throw new TypeError(`Failed to construct 'NavigationCurrentEntryChangeEvent': The provided value '${navigationType}' is not a valid enum value of type NavigationType.`);
      super(type, init);
      hidden.set(this, { from, navigationType });
    }
    get navigationType() { return hidden.get(this).navigationType; }
    get from() { return hidden.get(this).from; }
  }

  // ---- API method trackers
  function makeTracker(key, info, state) {
    const t = { key, info, state, entry: null, committed: settle(), finished: settle() };
    t.committed.promise.catch(() => {});
    t.finished.promise.catch(() => {});
    return t;
  }
  function cleanupTracker(t) {
    if (NAV.ongoingTracker === t) NAV.ongoingTracker = null;
    else if (t.key !== null && NAV.upcomingTraverse.get(t.key) === t) NAV.upcomingTraverse.delete(t.key);
    if (NAV.upcomingNonTraverse === t) NAV.upcomingNonTraverse = null;
  }
  function resolveTracker(t) {
    t.committed.resolve(t.entry);
    t.finished.resolve(t.entry);
    cleanupTracker(t);
  }
  function rejectTracker(t, err) {
    t.committed.reject(err);
    t.finished.reject(err);
    cleanupTracker(t);
  }
  const trackerResult = (t) => ({ committed: t.committed.promise, finished: t.finished.promise });
  const earlyError = (err) => ({ committed: Promise.reject(err), finished: Promise.reject(err) });
  function notifyCommitted(t, nhe, type) {
    t.entry = nhe;
    if (t.state !== undefined && type !== 'traverse') setEntryNavState(hidden.get(nhe).she, t.state);
    t.committed.resolve(nhe);
  }

  // Aborts the ongoing navigate event (a newer navigation, window.stop()).
  function abortOngoingNavigation(error) {
    const e = NAV.ongoingEvent;
    if (!e) return;
    NAV.focusChanged = false;
    NAV.suppressScroll = false;
    if (!error) error = domError('Navigation was aborted', 'AbortError');
    if (e.eventPhase !== 0) e.preventDefault();
    const st = hidden.get(e);
    if (st.abortController) st.abortController.abort(error);
    NAV.ongoingEvent = null;
    fireNavigateError(error);
    if (NAV.ongoingTracker) rejectTracker(NAV.ongoingTracker, error);
    if (NAV.transition) {
      hidden.get(NAV.transition).finished.reject(error);
      NAV.transition = null;
    }
  }
  function fireNavigateError(error) {
    let message = '';
    try { if (error && typeof error === 'object' && 'message' in error) message = `${error.message}`; } catch (x) { /* ignore */ }
    navFire(navigationObject, new ErrorEvent('navigateerror', { error, message }));
  }
  function waitForAll(promises, ok, fail) {
    let count = 0, done = false;
    for (const p of promises) {
      p.then(() => { if (!done && ++count === promises.length) { done = true; ok(); } },
        (r) => { if (!done) { done = true; fail(r); } });
    }
  }

  // The inner navigate event firing algorithm. `o`: { userInitiated,
  // sourceElement, formData, info, classicState, commitTraverse }.
  // Returns { canceled, intercepted }.
  function fireNavigate(type, dest, o) {
    if (navDisabled) {
      if (o.commitTraverse && hidden.get(dest).sameDocument) o.commitTraverse();
      return { canceled: false, intercepted: false };
    }
    // (The upcoming tracker is taken first: listeners of the aborted
    // navigation's signal may start other navigations.)
    const destKey = type === 'traverse' ? hidden.get(dest).key : null;
    let tracker = null;
    if (destKey !== null) {
      tracker = NAV.upcomingTraverse.get(destKey) || null;
      if (tracker) NAV.upcomingTraverse.delete(destKey);
    } else {
      tracker = NAV.upcomingNonTraverse;
      NAV.upcomingNonTraverse = null;
    }
    for (let i = 0; NAV.ongoingEvent && i < 16; i++) abortOngoingNavigation();
    NAV.ongoingTracker = tracker;
    const d = hidden.get(dest);
    const docUrl = N.navUrl();
    const canIntercept = canRewriteUrl(docUrl, d.url) && (d.sameDocument || type !== 'traverse');
    // (The browser's Back and Forward buttons always work.)
    const cancelable = type !== 'traverse' || (d.sameDocument && navIsTop() && !o.browserUI);
    const hashChange = type !== 'traverse' && stripFragment(d.url) === stripFragment(docUrl) &&
      fragmentOf(d.url) !== fragmentOf(docUrl);
    const controller = new AbortController();
    const e = new NavigateEvent('navigate', {
      cancelable, navigationType: type, destination: dest, canIntercept,
      userInitiated: !!o.userInitiated, hashChange, signal: controller.signal,
      formData: o.formData || null, info: tracker ? tracker.info : undefined,
    });
    const st = hidden.get(e);
    // (The source element may be another window's.)
    st.sourceElement = o.sourceElement || null;
    st.abortController = controller;
    NAV.ongoingEvent = e;
    NAV.focusChanged = false;
    NAV.suppressScroll = false;
    const notCanceled = navFire(navigationObject, e);
    if (!navActive()) {
      if (NAV.ongoingEvent === e) abortOngoingNavigation();
      return { canceled: true, intercepted: false };
    }
    if (!notCanceled || e.defaultPrevented) {
      if (!controller.signal.aborted && NAV.ongoingEvent === e) abortOngoingNavigation();
      return { canceled: true, intercepted: false };
    }
    if (controller.signal.aborted) return { canceled: true, intercepted: false };
    const intercepted = st.interception !== 'none';
    const fail = (reason) => {
      if (!navActive() || controller.signal.aborted) return;
      if (NAV.ongoingEvent === e) NAV.ongoingEvent = null;
      finishNavigateEvent(e, false);
      controller.abort(reason);
      fireNavigateError(reason);
      if (tracker) rejectTracker(tracker, reason);
      if (NAV.transition) {
        const ts = hidden.get(NAV.transition);
        ts.committed.reject(reason);
        ts.finished.reject(reason);
        NAV.transition = null;
      }
    };
    const runHandlers = () => {
      const promises = [];
      for (const h of st.handlers) {
        try { promises.push(Promise.resolve(h.call(undefined))); } catch (err) { promises.push(Promise.reject(err)); }
      }
      if (!promises.length) promises.push(Promise.resolve());
      waitForAll(promises, () => {
        if (!navActive() || controller.signal.aborted) return;
        if (NAV.ongoingEvent === e) NAV.ongoingEvent = null;
        finishNavigateEvent(e, true);
        if (tracker) resolveTracker(tracker);
        navFire(navigationObject, new Event('navigatesuccess'));
        if (NAV.transition) {
          hidden.get(NAV.transition).finished.resolve();
          NAV.transition = null;
        }
      }, fail);
    };
    if (intercepted) {
      const from = currentNHE();
      const transition = new NavigationTransition(TOKEN, type, from, dest);
      NAV.transition = transition;
      const commit = () => {
        st.interception = 'committed';
        if (type === 'push' || type === 'replace') urlAndHistoryUpdate(d.url, o.classicState === undefined ? NONE : o.classicState, type);
        else if (type === 'reload') updateNavigationEntries('reload', from, apiEntries());
        else if (type === 'traverse') o.commitTraverse();
        hidden.get(transition).committed.resolve();
      };
      if (st.precommit.length) {
        const pc = new NavigationPrecommitController(TOKEN, e);
        const promises = [];
        for (const h of st.precommit) {
          try { promises.push(Promise.resolve(h.call(undefined, pc))); } catch (err) { promises.push(Promise.reject(err)); }
        }
        waitForAll(promises, () => {
          if (!navActive() || controller.signal.aborted) return;
          commit();
          runHandlers();
        }, fail);
      } else {
        commit();
        runHandlers();
      }
    } else {
      if (type === 'traverse' && d.sameDocument) o.commitTraverse();
      if (d.sameDocument) runHandlers();
      else if (tracker) cleanupTracker(tracker);
    }
    return { canceled: false, intercepted };
  }
  // https://html.spec.whatwg.org/multipage/nav-history-apis.html#can-have-its-url-rewritten
  function canRewriteUrl(docUrl, target) {
    let a, b;
    try { a = new URL(docUrl); b = new URL(target); } catch (e) { return false; }
    if (a.protocol !== b.protocol || a.username !== b.username || a.password !== b.password || a.host !== b.host) return false;
    if (b.protocol === 'http:' || b.protocol === 'https:') return true;
    if (a.pathname !== b.pathname) return false;
    return true;
  }
  // Update the navigation API entries for a same-document navigation (S
  // already changed): currententrychange, then dispose for entries that
  // left the list.
  function updateNavigationEntries(type, oldCurrent, oldList) {
    navSave();
    if (navDisabled) return;
    const current = currentNHE();
    if (NAV.ongoingTracker && current) notifyCommitted(NAV.ongoingTracker, current, type);
    if (oldCurrent) navFire(navigationObject, new NavigationCurrentEntryChangeEvent('currententrychange', { navigationType: type, from: oldCurrent }));
    const now = new Set(apiEntries());
    for (const n of oldList) if (!now.has(n)) navFire(n, new Event('dispose'));
  }
  function commitEntry(she, handling) {
    if (handling === 'push') {
      S.list.splice(S.active + 1);
      S.list.push(she);
      S.active++;
      trimSession();
    } else {
      S.list[S.active] = she;
    }
  }
  // The URL and history update steps (pushState/replaceState, intercepted
  // push/replace navigations).
  function urlAndHistoryUpdate(url, serialized, handling) {
    const active = S.list[S.active];
    if (initialBlank) handling = 'replace';
    const oldCurrent = currentNHE(), oldList = apiEntries();
    const she = newEntry(url, {
      key: handling === 'push' ? navId() : active.key, origin: active.origin,
      state: serialized === NONE ? active.state : serialized,
    });
    commitEntry(she, handling);
    if (serialized !== NONE) historyState = navDeserialize(serialized);
    N.navSetUrl(url, handling !== 'push');
    updateNavigationEntries(handling, oldCurrent, oldList);
  }
  function queueHashChange(oldURL, newURL) {
    N.queueTask(() => {
      if (navActive()) navFire(G, new HashChangeEvent('hashchange', { oldURL, newURL }));
    });
  }
  function navigateToFragment(url, handling, o) {
    const r = fireNavigate(handling, destinationFor(url, true, o.navState), o);
    if (r.canceled || r.intercepted) return;
    const oldUrl = N.navUrl();
    const active = S.list[S.active];
    const oldCurrent = currentNHE(), oldList = apiEntries();
    const she = newEntry(url, {
      key: handling === 'push' ? navId() : active.key, origin: active.origin, navState: o.navState,
    });
    commitEntry(she, handling);
    historyState = null;
    N.navSetUrl(url, handling !== 'push');
    scrollToFragment(fragmentOf(url));
    updateNavigationEntries(handling, oldCurrent, oldList);
    if (oldUrl !== url) queueHashChange(oldUrl, url);
  }
  function savePending(type, url, navState, key) {
    S.pending = { type, url, navState, key };
    navSave();
    S.pending = undefined;
  }
  // HTML's navigate, for this window's navigable: returns false when the
  // navigation was handled here (same-document, canceled, intercepted),
  // else the history handling of the cross-document navigation to start.
  function beginNavigate(url, handling, o) {
    ensureNav();
    // (A document being left goes nowhere else.)
    if (NAV.unloading) return false;
    const docUrl = N.navUrl();
    if (handling === 'auto') handling = url === docUrl || initialBlank ? 'replace' : 'push';
    if (handling === 'push' && o.source === 'location' && G.document && G.document.readyState !== 'complete') handling = 'replace';
    if (handling === 'push' && initialBlank) handling = 'replace';
    if (o.post && o.sourceElement && G.HTMLFormElement && o.sourceElement instanceof G.HTMLFormElement && !o.formData) {
      try { o.formData = new FormData(o.sourceElement); } catch (e) { o.formData = null; }
    }
    if (!o.post && handling !== 'reload' && url.includes('#') && stripFragment(url) === stripFragment(docUrl)) {
      // A fragment navigation not started by navigate() keeps the current
      // entry's navigation API state.
      if (o.source !== 'api' && o.navState === undefined) o.navState = S.list[S.active].navState;
      navigateToFragment(url, handling, o);
      return false;
    }
    const r = fireNavigate(handling, destinationFor(url, false, o.navState), o);
    if (r.canceled || r.intercepted) return false;
    savePending(handling, url, o.navState);
    return handling;
  }
  // Same-document traversal to `she` (already checked to be this
  // document's): the history step application.
  function applyTraversal(she) {
    const i = S.list.indexOf(she);
    if (i < 0) return;
    const oldUrl = N.navUrl();
    const oldCurrent = currentNHE(), oldList = apiEntries();
    const delta = i - S.active;
    S.active = i;
    if (navIsTop()) N.navTraversed(she.url, delta, scrollRestoration === 'auto');
    else N.navSetUrl(she.url, true);
    historyState = navDeserialize(she.state);
    updateNavigationEntries('traverse', oldCurrent, oldList);
    navFire(G, new PopStateEvent('popstate', { state: historyState }));
    if (fragmentOf(oldUrl) !== fragmentOf(she.url)) queueHashChange(oldUrl, she.url);
  }
  function traverseToEntry(she, tracker, browserUI) {
    N.queueTask(() => {
      if (!navActive()) return;
      const i = S.list.indexOf(she);
      if (i < 0) {
        if (tracker) rejectTracker(tracker, domError('A non-existent key was given.', 'InvalidStateError'));
        return;
      }
      if (i === S.active) {
        if (tracker) { tracker.entry = currentNHE(); resolveTracker(tracker); }
        return;
      }
      const sameDocument = she.doc === DOC_ID;
      if (!sameDocument && navIsTop() && she.origin !== S.list[S.active].origin) {
        // Another origin's document: nothing to tell this one about.
        N.navGo(i - S.active);
        return;
      }
      const r = fireNavigate('traverse', destinationForEntry(she), {
        browserUI, userInitiated: browserUI,
        commitTraverse: () => applyTraversal(she),
      });
      if (r.canceled || sameDocument) return;
      // Another document: load it (a frame), or ask the user agent.
      const delta = i - S.active;
      savePending('traverse', she.url, undefined, she.key);
      if (navIsTop()) N.navGo(delta);
      else N.navNavigate(she.url, 'traverse', true);
    });
  }

  class History {
    constructor(token) { if (token !== TOKEN) illegal(); }
    get length() {
      ensureNav();
      if (!navActive()) throw domError("Failed to read the 'length' property from 'History': May not use a History object associated with a Document that is not fully active", 'SecurityError');
      return S.list.length;
    }
    get state() {
      ensureNav();
      if (!navActive()) throw domError("Failed to read the 'state' property from 'History': May not use a History object associated with a Document that is not fully active", 'SecurityError');
      return historyState;
    }
    get scrollRestoration() { return scrollRestoration; }
    set scrollRestoration(v) { if (v === 'auto' || v === 'manual') scrollRestoration = v; }
    back() { this.go(-1); }
    forward() { this.go(1); }
    go(delta = 0) {
      ensureNav();
      if (!navActive()) throw domError("Failed to execute 'go' on 'History': May not use a History object associated with a Document that is not fully active", 'SecurityError');
      delta = Math.trunc(Number(delta)) || 0;
      if (NAV.unloading) return;
      if (delta === 0) {
        const url = N.navUrl();
        const h = beginNavigate(url, 'reload', { source: 'other' });
        if (h) N.navNavigate(url, 'reload', true);
        return;
      }
      const target = S.list[S.active + delta];
      if (!target) return;
      traverseToEntry(target, null);
    }
    pushState(data, unused, url = null) { pushOrReplaceState(data, url, 'push'); }
    replaceState(data, unused, url = null) { pushOrReplaceState(data, url, 'replace'); }
  }
  // pushState/replaceState calls in progress (each in the last one's
  // navigate event).
  const MAX_STATE_DEPTH = 100;
  let stateDepth = 0;
  function pushOrReplaceState(data, url, handling) {
    ensureNav();
    if (!navActive()) throw domError(`Failed to execute '${handling}State' on 'History': May not use a History object associated with a Document that is not fully active`, 'SecurityError');
    let serialized = data === undefined ? null : navSerialize(data);
    if (serialized === undefined) serialized = null;
    const docUrl = N.navUrl();
    let newUrl = docUrl;
    if (url !== null && url !== undefined) {
      const resolved = N.resolve(`${url}`, G.document && G.document.baseURI ? G.document.baseURI : docUrl);
      if (resolved === null) throw domError(`Failed to execute '${handling}State' on 'History': Invalid URL '${url}'`, 'SecurityError');
      if (!canRewriteUrl(docUrl, resolved)) {
        throw domError(`Failed to execute '${handling}State' on 'History': A history state object with URL '${resolved}' cannot be created in a document with origin '${originOf(docUrl)}' and URL '${docUrl}'.`, 'SecurityError');
      }
      newUrl = resolved;
    }
    // A navigate listener that calls this again recurses without end.
    if (stateDepth >= MAX_STATE_DEPTH) throw domError(`Failed to execute '${handling}State' on 'History': Too many nested calls`, 'SecurityError');
    stateDepth++;
    let r;
    try {
      r = fireNavigate(handling, destinationFor(newUrl, true, undefined), { classicState: serialized });
    } finally {
      stateDepth--;
    }
    if (r.canceled || r.intercepted) return;
    urlAndHistoryUpdate(newUrl, serialized, handling);
  }
  global('History', History);
  const historyObject = new History(TOKEN);
  def(G, 'history', { get: () => historyObject });

  class Navigation extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
      hidden.set(this, { handlers: {} });
    }
    entries() { return apiEntries(); }
    get currentEntry() { return currentNHE(); }
    updateCurrentEntry(options) {
      if (options === null || options === undefined || typeof options !== 'object') throw new TypeError("Failed to execute 'updateCurrentEntry' on 'Navigation': 1 argument required.");
      if (!('state' in options) && options.state === undefined && !Object.prototype.hasOwnProperty.call(options, 'state')) {
        // `state` is a required member (its value may be undefined).
        let has = false;
        for (const k in options) if (k === 'state') has = true;
        if (!has) throw new TypeError("Failed to execute 'updateCurrentEntry' on 'Navigation': Failed to read the 'state' property from 'NavigationUpdateCurrentEntryOptions': Required member is undefined.");
      }
      const current = currentNHE();
      if (current === null) throw domError("Failed to execute 'updateCurrentEntry' on 'Navigation': updateCurrentEntry() cannot be called when navigation.currentEntry is null.", 'InvalidStateError');
      const serialized = navSerialize(options.state);
      setEntryNavState(hidden.get(current).she, serialized);
      navSave();
      navFire(this, new NavigationCurrentEntryChangeEvent('currententrychange', { navigationType: null, from: current }));
    }
    get transition() { return NAV.transition; }
    get activation() {
      ensureNav();
      if (!navActivation || navDisabled || !navActive()) return null;
      if (!navActivation.object) navActivation.object = new NavigationActivation(TOKEN, navActivation);
      return navActivation.object;
    }
    get canGoBack() {
      const list = apiShes();
      return list.length > 0 && list.indexOf(S.list[S.active]) > 0;
    }
    get canGoForward() {
      const list = apiShes();
      const i = list.indexOf(S.list[S.active]);
      return i >= 0 && i < list.length - 1;
    }
    navigate(url, options = {}) {
      ensureNav();
      if (options === null || options === undefined) options = {};
      const history = options.history === undefined ? 'auto' : `${options.history}`;
      if (!['auto', 'push', 'replace'].includes(history)) throw new TypeError(`Failed to execute 'navigate' on 'Navigation': The provided value '${history}' is not a valid enum value of type NavigationHistoryBehavior.`);
      const s = `${url}`;
      let abs;
      try {
        abs = new URL(s, G.document && G.document.baseURI ? G.document.baseURI : N.navUrl()).href;
      } catch (e) {
        return earlyError(domError(`Failed to execute 'navigate' on 'Navigation': Invalid URL '${s}'.`, 'SyntaxError'));
      }
      if (history === 'push' && (abs.startsWith('javascript:') || initialBlank)) {
        return earlyError(domError("Failed to execute 'navigate' on 'Navigation': A 'push' navigation was explicitly requested, but only a 'replace' navigation is possible.", 'NotSupportedError'));
      }
      let navState;
      if (options.state !== undefined) {
        try { navState = navSerialize(options.state); } catch (e) { return earlyError(e); }
      }
      if (!navActive()) return earlyError(domError("Failed to execute 'navigate' on 'Navigation': The document is not fully active.", 'InvalidStateError'));
      if (NAV.unloading) return earlyError(domError("Failed to execute 'navigate' on 'Navigation': Navigation is not allowed while the document is unloading.", 'InvalidStateError'));
      const tracker = makeTracker(null, options.info, navState);
      if (!navDisabled) NAV.upcomingNonTraverse = tracker;
      if (abs.startsWith('javascript:')) {
        if (NAV.upcomingNonTraverse === tracker) NAV.upcomingNonTraverse = null;
        G.location.href = abs;
        return trackerResult(tracker);
      }
      const handling = beginNavigate(abs, history, { source: 'api', navState });
      if (handling) N.navNavigate(abs, handling, false);
      if (NAV.upcomingNonTraverse === tracker) {
        NAV.upcomingNonTraverse = null;
        return earlyError(domError('Navigation was aborted', 'AbortError'));
      }
      return trackerResult(tracker);
    }
    reload(options = {}) {
      ensureNav();
      if (options === null || options === undefined) options = {};
      let navState = S.list[S.active].navState;
      if (options.state !== undefined) {
        try { navState = navSerialize(options.state); } catch (e) { return earlyError(e); }
      }
      if (!navActive()) return earlyError(domError("Failed to execute 'reload' on 'Navigation': The document is not fully active.", 'InvalidStateError'));
      if (NAV.unloading) return earlyError(domError("Failed to execute 'reload' on 'Navigation': Navigation is not allowed while the document is unloading.", 'InvalidStateError'));
      const tracker = makeTracker(null, options.info, navState);
      if (!navDisabled) NAV.upcomingNonTraverse = tracker;
      const url = N.navUrl();
      const handling = beginNavigate(url, 'reload', { source: 'api', navState });
      if (handling) N.navNavigate(url, 'reload', true);
      if (NAV.upcomingNonTraverse === tracker) {
        NAV.upcomingNonTraverse = null;
        return earlyError(domError('Navigation was aborted', 'AbortError'));
      }
      return trackerResult(tracker);
    }
    traverseTo(key, options = {}) {
      ensureNav();
      if (navDisabled || !navActive()) return earlyError(domError("Failed to execute 'traverseTo' on 'Navigation': Invalid state.", 'InvalidStateError'));
      key = `${key}`;
      const she = apiShes().find((e) => e.key === key);
      if (!she) return earlyError(domError("Failed to execute 'traverseTo' on 'Navigation': Invalid key", 'InvalidStateError'));
      return performTraversal(she, options);
    }
    back(options = {}) {
      ensureNav();
      const list = apiShes();
      const i = list.indexOf(S.list[S.active]);
      if (navDisabled || i <= 0) return earlyError(domError("Failed to execute 'back' on 'Navigation': Cannot go back", 'InvalidStateError'));
      return performTraversal(list[i - 1], options);
    }
    forward(options = {}) {
      ensureNav();
      const list = apiShes();
      const i = list.indexOf(S.list[S.active]);
      if (navDisabled || i < 0 || i >= list.length - 1) return earlyError(domError("Failed to execute 'forward' on 'Navigation': Cannot go forward", 'InvalidStateError'));
      return performTraversal(list[i + 1], options);
    }
  }
  eventHandlers(Navigation.prototype, ['navigate', 'navigatesuccess', 'navigateerror', 'currententrychange']);
  function performTraversal(she, options) {
    if (options === null || options === undefined) options = {};
    if (!navActive()) return earlyError(domError('The document is not fully active.', 'InvalidStateError'));
    if (NAV.unloading) return earlyError(domError('Navigation is not allowed while the document is unloading.', 'InvalidStateError'));
    const current = S.list[S.active];
    if (current.key === she.key) {
      const n = currentNHE();
      return { committed: Promise.resolve(n), finished: Promise.resolve(n) };
    }
    const existing = NAV.upcomingTraverse.get(she.key);
    if (existing) return trackerResult(existing);
    const t = makeTracker(she.key, options.info, undefined);
    NAV.upcomingTraverse.set(she.key, t);
    traverseToEntry(she, t);
    return trackerResult(t);
  }
  const navigationObject = new Navigation(TOKEN);
  def(G, 'navigation', { get: () => navigationObject });
  for (const [name, C] of [['Navigation', Navigation], ['NavigationHistoryEntry', NavigationHistoryEntry],
    ['NavigationDestination', NavigationDestination], ['NavigationTransition', NavigationTransition],
    ['NavigationActivation', NavigationActivation], ['NavigationPrecommitController', NavigationPrecommitController], ['NavigateEvent', NavigateEvent],
    ['NavigationCurrentEntryChangeEvent', NavigationCurrentEntryChangeEvent]]) {
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    global(name, C);
  }
  N.navRegisterHook('unloading', (on) => { NAV.unloading = !!on; });
  N.navRegisterHook('stop', () => { if (navActive()) abortOngoingNavigation(); });
  // The window's frame went away: nothing pending settles any more.
  N.navRegisterHook('destroy', (detached) => {
    if (!detached) {
      // Unloaded by a navigation: a cross-document navigation it started
      // is not aborted.
      NAV.ongoingEvent = null;
      return;
    }
    const err = domError('Navigation was aborted', 'AbortError');
    abortOngoingNavigation(err);
    for (const t of Array.from(NAV.upcomingTraverse.values())) rejectTracker(t, err);
    if (NAV.upcomingNonTraverse) rejectTracker(NAV.upcomingNonTraverse, err);
  });
  // The browser's Back and Forward: to entry `index`, at `url`. Returns
  // whether it is one of this document (else the browser loads it).
  N.navRegisterHook('traverse', (index, url) => {
    ensureNav();
    const she = S.list[index];
    if (!she || she.doc !== DOC_ID || she.url !== url) return false;
    traverseToEntry(she, null, true);
    return true;
  });
  // The document is back (it was kept when the tab left it), at entry
  // `index` of the tab's history as it is now: what came after may differ.
  N.navRegisterHook('restore', (json) => {
    ensureNav();
    const seed = JSON.parse(json);
    const own = new Map(S.list.filter((e) => e.doc === DOC_ID).map((e) => [e.id, e]));
    const doc = `b${seed.entries[seed.index].doc}`;
    const all = sessionFromSeed(seed).list;
    const from = seed.entries[seed.active].url ? all[seed.active] : null;
    const list = all.map((e) => {
      if (e.doc !== doc) return e;
      const mine = own.get(e.id);
      if (mine) return mine;
      e.doc = DOC_ID;
      return e;
    });
    S = { list, active: seed.index };
    NAV.ongoingEvent = null;
    NAV.upcomingNonTraverse = null;
    NAV.upcomingTraverse.clear();
    if (!navDisabled) navActivation = { from: from && from.origin === list[seed.index].origin ? from : null, type: 'traverse', entry: list[seed.index] };
    navSave();
  });
  // The browser goes to a fragment of this document (the address bar): it
  // has the entry, and sets the URL after this.
  N.navRegisterHook('fragment', (url, handling) => {
    ensureNav();
    const active = S.list[S.active];
    const oldCurrent = currentNHE(), oldList = apiEntries();
    commitEntry(newEntry(url, {
      key: handling === 'push' ? navId() : active.key, origin: active.origin, navState: active.navState,
    }), handling);
    historyState = null;
    updateNavigationEntries(handling, oldCurrent, oldList);
  });
  // Navigations started by the user agent (location, links, forms).
  N.navRegisterHook('navigate', function (url, handling, source, sourceElement, post, userInitiated) {
    ensureNav();
    if (!navActive()) return true;
    return !!beginNavigate(url, handling, { source, sourceElement, post, userInitiated });
  });

  // Web Storage, IndexedDB and the Cache API: storage.js.

  // ------------------------------------------------------------ view transitions

  // document.startViewTransition() (CSS View Transitions 1 and 2), without
  // capture or animation: the update callback runs as the standard
  // schedules it, and since no old or new state is captured, a transition
  // that is not skipped earlier is skipped when it would be activated
  // (`ready` rejects with an InvalidStateError, marked as handled;
  // `finished` follows `updateCallbackDone`).
  class ViewTransitionTypeSet {
    constructor(token, values) {
      if (token !== TOKEN) illegal();
      hidden.set(this, new Set(values));
    }
    get size() { return hidden.get(this).size; }
    add(v) { hidden.get(this).add(`${v}`); return this; }
    delete(v) { return hidden.get(this).delete(`${v}`); }
    has(v) { return hidden.get(this).has(`${v}`); }
    clear() { hidden.get(this).clear(); }
    forEach(cb, thisArg) { for (const v of hidden.get(this)) cb.call(thisArg, v, v, this); }
    entries() { return hidden.get(this).entries(); }
    keys() { return hidden.get(this).values(); }
    values() { return hidden.get(this).values(); }
  }
  Object.defineProperty(ViewTransitionTypeSet.prototype, Symbol.iterator, {
    value: ViewTransitionTypeSet.prototype.values, writable: true, configurable: true,
  });
  Object.defineProperty(ViewTransitionTypeSet.prototype, Symbol.toStringTag, { value: 'ViewTransitionTypeSet', configurable: true });
  const activeTransitions = new WeakMap();
  const updateQueues = new WeakMap();
  const vtSetTimeout = G.setTimeout, vtClearTimeout = G.clearTimeout;
  const settle = () => {
    let resolve, reject;
    const promise = new Promise((a, b) => { resolve = a; reject = b; });
    return { promise, resolve, reject };
  };
  class ViewTransition {
    constructor(token, doc, update, types) {
      if (token !== TOKEN) illegal();
      const st = {
        doc, update, phase: 'pending-capture',
        types: new ViewTransitionTypeSet(TOKEN, types),
        done: settle(), ready: settle(), finished: settle(),
        // Settles like `done`: `finished` follows it, which must not count
        // as a handler of the page's promise (`unhandledrejection`).
        updated: settle(),
      };
      hidden.set(this, st);
    }
    get updateCallbackDone() { return hidden.get(this).done.promise; }
    get ready() { return hidden.get(this).ready.promise; }
    get finished() { return hidden.get(this).finished.promise; }
    get types() { return hidden.get(this).types; }
    get transitionRoot() { return hidden.get(this).doc.documentElement; }
    skipTransition() {
      const st = hidden.get(this);
      if (st.phase !== 'done') skipTransition(this, domError('Transition was skipped', 'AbortError'));
    }
  }
  Object.defineProperty(ViewTransition.prototype, Symbol.toStringTag, { value: 'ViewTransition', configurable: true });
  const phaseBefore = (phase, other) => {
    const order = ['pending-capture', 'update-callback-called', 'animating', 'done'];
    return order.indexOf(phase) < order.indexOf(other);
  };
  function scheduleUpdate(t) {
    const st = hidden.get(t);
    let q = updateQueues.get(st.doc);
    if (!q) updateQueues.set(st.doc, (q = []));
    q.push(t);
    N.queueTask(() => {
      const list = updateQueues.get(st.doc) || [];
      updateQueues.set(st.doc, []);
      for (const x of list) callUpdate(x);
    });
  }
  function callUpdate(t) {
    const st = hidden.get(t);
    if (st.phase !== 'done') st.phase = 'update-callback-called';
    let p;
    if (st.update === null) p = Promise.resolve();
    else {
      try {
        p = Promise.resolve(st.update.call(undefined));
      } catch (e) {
        p = Promise.reject(e);
      }
    }
    // The implementation-defined update callback timeout (as in Chrome).
    const timer = vtSetTimeout(() => {
      if (st.phase === 'update-callback-called') skipTransition(t, domError('Transition update callback timed out', 'TimeoutError'));
    }, 4000);
    p.then(() => {
      vtClearTimeout(timer);
      st.done.resolve();
      st.updated.resolve();
      activate(t);
    }, (reason) => {
      vtClearTimeout(timer);
      st.done.reject(reason);
      st.updated.reject(reason);
      if (st.phase === 'done') return;
      skipTransition(t, reason);
    });
  }
  // Activation would capture the new state and start the animations; there
  // is nothing captured, so the transition is skipped.
  function activate(t) {
    const st = hidden.get(t);
    if (st.phase === 'done') return;
    st.ready.promise.catch(() => {});
    skipTransition(t, domError('View transitions are not rendered', 'InvalidStateError'));
  }
  function skipTransition(t, reason) {
    const st = hidden.get(t);
    if (phaseBefore(st.phase, 'update-callback-called')) scheduleUpdate(t);
    if (activeTransitions.get(st.doc) === t) activeTransitions.delete(st.doc);
    st.phase = 'done';
    st.ready.reject(reason);
    st.finished.resolve(st.updated.promise.then(() => undefined));
  }
  function startViewTransition(options = undefined) {
    const doc = this;
    let update = null;
    let types = [];
    if (typeof options === 'function') update = options;
    else if (options !== undefined && options !== null) {
      if (typeof options !== 'object') throw new TypeError("Failed to execute 'startViewTransition' on 'Document': The provided value is not of type 'StartViewTransitionOptions'.");
      const u = options.update;
      if (u !== undefined && u !== null) {
        if (typeof u !== 'function') throw new TypeError("Failed to execute 'startViewTransition' on 'Document': The 'update' member is not a function.");
        update = u;
      }
      if (options.types !== undefined && options.types !== null) types = Array.from(options.types, (v) => `${v}`);
      const roots = options.shadowRoots;
      if (roots !== undefined) {
        const bad = () => new TypeError("Failed to execute 'startViewTransition' on 'Document': The 'shadowRoots' member is not a sequence of ShadowRoot.");
        if (roots === null || typeof roots !== 'object' || typeof roots[Symbol.iterator] !== 'function') throw bad();
        for (const r of roots) if (!(G.ShadowRoot && r instanceof G.ShadowRoot)) throw bad();
      }
    }
    const t = new ViewTransition(TOKEN, doc, update, types);
    const st = hidden.get(t);
    if (!doc.defaultView) {
      // Not fully active: skipped (the callback still runs).
      skipTransition(t, domError('The document is not fully active', 'InvalidStateError'));
      return t;
    }
    if (doc.visibilityState === 'hidden') {
      st.ready.promise.catch(() => {});
      skipTransition(t, domError('The document is hidden', 'InvalidStateError'));
      return t;
    }
    const active = activeTransitions.get(doc);
    if (active) skipTransition(active, domError('Skipped by a new transition', 'AbortError'));
    activeTransitions.set(doc, t);
    // The old state would be captured at the next rendering opportunity,
    // then the update callback is scheduled.
    N.queueTask(() => {
      if (st.phase === 'done') return;
      scheduleUpdate(t);
    });
    return t;
  }
  if (G.Document) {
    method(Document.prototype, 'startViewTransition', startViewTransition);
    getter(Document.prototype, 'activeViewTransition', function () {
      return activeTransitions.get(this) || null;
    });
  }
  global('ViewTransition', ViewTransition);
  global('ViewTransitionTypeSet', ViewTransitionTypeSet);

  // ------------------------------------------------------------ small APIs

  let idleId = 0;
  const idle = new Map();
  global('requestIdleCallback', function requestIdleCallback(cb, opts) {
    const id = ++idleId;
    const start = performance.now();
    idle.set(id, setTimeout(() => {
      idle.delete(id);
      cb({ didTimeout: false, timeRemaining: () => Math.max(0, 50 - (performance.now() - start)) });
    }, 1));
    return id;
  });
  global('cancelIdleCallback', function cancelIdleCallback(id) {
    const t = idle.get(id);
    if (t !== undefined) {
      clearTimeout(t);
      idle.delete(id);
    }
  });

  // IntersectionObserver and ResizeObserver
  // (https://w3c.github.io/IntersectionObserver/,
  // https://drafts.csswg.org/resize-observer/). The embedder runs the
  // observation steps in "update the rendering" (observers.rs): `resize`
  // after style and layout, `intersection` after the frame's layout; the
  // geometry comes from its layout (`N.intersections`, `N.boxSizes`).
  // Observers register with `N.observerTargets`, which holds them weakly:
  // the targets keep their observers alive.
  const reportCallbackError = G.reportError;
  const ioState = (o) => {
    const s = o !== null && typeof o === 'object' ? hidden.get(o) : undefined;
    if (!s || s.kind !== 'io') throw new TypeError('Illegal invocation');
    return s;
  };
  const roState = (o) => {
    const s = o !== null && typeof o === 'object' ? hidden.get(o) : undefined;
    if (!s || s.kind !== 'ro') throw new TypeError('Illegal invocation');
    return s;
  };
  // Nodes of any window (targets and roots may be in other frames).
  // (Worker realms run this prelude too: their `Node` is a member-less
  // stub, and no value is a node there.)
  const nodeTypeDesc = G.Node && Object.getOwnPropertyDescriptor(G.Node.prototype, 'nodeType');
  const nodeTypeOf = nodeTypeDesc && nodeTypeDesc.get ? nodeTypeDesc.get : () => 0;
  const nodeType = (v) => {
    if (v === null || typeof v !== 'object') return 0;
    try { return nodeTypeOf.call(v); } catch (e) { return 0; }
  };
  const isElement = (v) => nodeType(v) === 1;
  const isDocument = (v) => nodeType(v) === 9;
  // Absolute length units in CSS px (rounded down, as in browsers).
  const UNITS = { px: 1, cm: 96 / 2.54, mm: 96 / 25.4, q: 96 / 101.6, in: 96, pt: 4 / 3, pc: 16 };
  // "Parse a root margin": 1 to 4 lengths in px or percentages.
  function parseMargin(text, what) {
    const tokens = String(text).trim().split(/\s+/).filter((t) => t !== '');
    if (tokens.length > 4) throw domError(`Failed to construct 'IntersectionObserver': Extra text found at the end of ${what}.`, 'SyntaxError');
    const sides = tokens.map((t) => {
      const m = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(px|cm|mm|q|in|pt|pc|%)?$/i.exec(t);
      if (!m || (!m[2] && +m[1] !== 0)) throw domError(`Failed to construct 'IntersectionObserver': ${what} must be specified in pixels or percent.`, 'SyntaxError');
      const unit = (m[2] || 'px').toLowerCase();
      if (unit === '%') return [+m[1], true];
      if (unit === 'px') return [+m[1], false];
      return [Math.trunc(+m[1] * UNITS[unit]), false];
    });
    if (sides.length === 0) sides.push([0, false]);
    while (sides.length < 4) sides.push(sides[sides.length === 3 ? 1 : sides.length === 2 ? 0 : 0]);
    // top, right, bottom, left
    return sides;
  }
  const marginText = (m) => m.map(([v, p]) => (p ? `${v}%` : `${v}px`)).join(' ');
  const marginFlat = (m) => m.flatMap(([v, p]) => [v, p]);

  class IntersectionObserverEntry {
    constructor(init) {
      if (init === null || typeof init !== 'object') throw new TypeError("Failed to construct 'IntersectionObserverEntry': 1 argument required, but only 0 present.");
      const rect = (r) => (r == null ? null : r instanceof DOMRectReadOnly ? r : DOMRectReadOnly.fromRect(r));
      hidden.set(this, {
        time: +init.time || 0,
        rootBounds: rect(init.rootBounds),
        boundingClientRect: rect(init.boundingClientRect) || new DOMRectReadOnly(),
        intersectionRect: rect(init.intersectionRect) || new DOMRectReadOnly(),
        isIntersecting: !!init.isIntersecting,
        isVisible: !!init.isVisible,
        intersectionRatio: +init.intersectionRatio || 0,
        target: init.target,
      });
    }
  }
  for (const name of ['time', 'rootBounds', 'boundingClientRect', 'intersectionRect', 'isIntersecting', 'isVisible', 'intersectionRatio', 'target']) {
    getter(IntersectionObserverEntry.prototype, name, function () {
      const s = hidden.get(this);
      if (!s || !('intersectionRatio' in s)) throw new TypeError('Illegal invocation');
      return s[name];
    });
  }
  def(IntersectionObserverEntry.prototype, Symbol.toStringTag, { value: 'IntersectionObserverEntry', enumerable: false });

  class IntersectionObserver {
    constructor(callback, options = {}) {
      if (typeof callback !== 'function') throw new TypeError("Failed to construct 'IntersectionObserver': The callback provided as parameter 1 is not a function.");
      if (options === null || typeof options !== 'object') options = {};
      let root = options.root;
      if (root === undefined) root = null;
      if (root !== null && !isElement(root) && !isDocument(root)) throw new TypeError("Failed to construct 'IntersectionObserver': Failed to read the 'root' property from 'IntersectionObserverInit': The provided value is not of type '(Document or Element)'.");
      const rootMargin = parseMargin(options.rootMargin === undefined ? '0px' : options.rootMargin, 'rootMargin');
      const scrollMargin = parseMargin(options.scrollMargin === undefined ? '0px' : options.scrollMargin, 'scrollMargin');
      let t = options.threshold === undefined ? [0] : options.threshold;
      t = (t !== null && typeof t === 'object' && typeof t[Symbol.iterator] === 'function') ? Array.from(t, Number) : [Number(t)];
      for (const v of t) {
        if (!Number.isFinite(v)) throw new TypeError("Failed to construct 'IntersectionObserver': The provided double value is non-finite.");
        if (!(v >= 0 && v <= 1)) throw new RangeError("Failed to construct 'IntersectionObserver': Threshold values must be numbers between 0 and 1");
      }
      t.sort((a, b) => a - b);
      if (t.length === 0) t.push(0);
      const delay = Math.max(0, Math.floor(Number(options.delay) || 0));
      const trackVisibility = !!options.trackVisibility;
      if (trackVisibility && delay < 100) throw domError("Failed to construct 'IntersectionObserver': To enable the 'trackVisibility' option, you must also use a 'delay' option with a value of at least 100. Visibility is more expensive to compute than the basic intersection; enabling this option may negatively affect your page's performance. Please make sure you *really* need visibility tracking before enabling the 'trackVisibility' option.", 'NotSupportedError');
      hidden.set(this, {
        kind: 'io', callback, root, rootMargin, scrollMargin, thresholds: Object.freeze(t),
        delay, trackVisibility,
        // target -> [previousThresholdIndex, previousIsIntersecting]
        targets: new Map(), queue: [],
      });
      N.observerTargets(this, 0, []);
    }
    get root() { return ioState(this).root; }
    get rootMargin() { return marginText(ioState(this).rootMargin); }
    get scrollMargin() { return marginText(ioState(this).scrollMargin); }
    get thresholds() { return ioState(this).thresholds; }
    get delay() { return ioState(this).delay; }
    get trackVisibility() { return ioState(this).trackVisibility; }
    observe(target) {
      const s = ioState(this);
      if (!isElement(target)) throw new TypeError("Failed to execute 'observe' on 'IntersectionObserver': parameter 1 is not of type 'Element'.");
      if (s.targets.has(target)) return;
      s.targets.set(target, [-1, false]);
      N.observerTarget(this, 0, target, true);
    }
    unobserve(target) {
      const s = ioState(this);
      if (!isElement(target)) throw new TypeError("Failed to execute 'unobserve' on 'IntersectionObserver': parameter 1 is not of type 'Element'.");
      if (s.targets.delete(target)) N.observerTarget(this, 0, target, false);
    }
    disconnect() {
      const s = ioState(this);
      s.targets.clear();
      N.observerTargets(this, 0, []);
    }
    takeRecords() {
      const s = ioState(this);
      const q = s.queue;
      s.queue = [];
      return q;
    }
  }
  def(IntersectionObserver.prototype, Symbol.toStringTag, { value: 'IntersectionObserver', enumerable: false });
  global('IntersectionObserver', IntersectionObserver);
  global('IntersectionObserverEntry', IntersectionObserverEntry);

  const rectAt = (a, i) => new DOMRectReadOnly(a[i], a[i + 1], a[i + 2], a[i + 3]);
  let ioTaskQueued = false;
  // "Notify intersection observers" (a task on the IO task source).
  function notifyIntersectionObservers() {
    ioTaskQueued = false;
    for (const o of N.observers(0)) {
      const s = hidden.get(o);
      if (!s || s.queue.length === 0) continue;
      const q = s.queue;
      s.queue = [];
      try {
        s.callback.call(o, q, o);
      } catch (e) {
        reportCallbackError.call(G, e);
      }
      N.microtasks();
    }
  }
  // "Run the update intersection observations steps".
  function updateIntersections() {
    const time = performance.now();
    let queued = false;
    const observers = N.observers(0);
    // One measurement of every target and root of the step.
    const nodes = [];
    for (const o of observers) {
      const s = hidden.get(o);
      if (!s || s.targets.size === 0) continue;
      for (const t of s.targets.keys()) nodes.push(t);
      if (s.root !== null && isElement(s.root)) nodes.push(s.root);
    }
    if (nodes.length === 0) return;
    N.beginObservation(nodes);
    try {
      queued = updateObservers(observers, time);
    } finally {
      N.endObservation();
    }
    if (queued && !ioTaskQueued) {
      ioTaskQueued = true;
      N.queueTask(notifyIntersectionObservers);
    }
  }
  function updateObservers(observers, time) {
    let queued = false;
    for (const o of observers) {
      const s = hidden.get(o);
      if (!s || s.targets.size === 0) continue;
      const targets = [...s.targets.keys()];
      const geometry = N.intersections(s.root, marginFlat(s.rootMargin), marginFlat(s.scrollMargin), targets);
      for (let i = 0; i < targets.length; i++) {
        const target = targets[i];
        const prev = s.targets.get(target);
        if (!prev) continue;
        // With the implicit root, targets in documents without a browsing
        // context are not observed (no initial notification either).
        if (s.root === null && !(target.ownerDocument && target.ownerDocument.defaultView)) continue;
        const g = geometry[i];
        const intersects = g[4] === 1;
        const targetArea = g[2] * g[3];
        const intersectionArea = intersects ? g[7] * g[8] : 0;
        let ratio;
        if (targetArea > 0) ratio = Math.min(1, intersectionArea / targetArea);
        else ratio = intersects ? 1 : 0;
        const th = s.thresholds;
        let thresholdIndex = 0;
        if (intersects) {
          thresholdIndex = th.length;
          for (let k = 0; k < th.length; k++) {
            if (th[k] > ratio) { thresholdIndex = k; break; }
          }
        }
        // As in browsers, a target is intersecting once it crossed the
        // lowest threshold (an edge-adjacent target meets `threshold: 0`).
        const isIntersecting = thresholdIndex > 0;
        if (thresholdIndex === prev[0] && isIntersecting === prev[1]) continue;
        prev[0] = thresholdIndex;
        prev[1] = isIntersecting;
        const entry = Object.create(IntersectionObserverEntry.prototype);
        hidden.set(entry, {
          time,
          rootBounds: g[9] === 1 ? rectAt(g, 10) : null,
          boundingClientRect: rectAt(g, 0),
          intersectionRect: intersects ? rectAt(g, 5) : new DOMRectReadOnly(),
          isIntersecting,
          isVisible: s.trackVisibility && isIntersecting,
          intersectionRatio: ratio,
          target,
        });
        s.queue.push(entry);
        queued = true;
      }
    }
    return queued;
  }

  class ResizeObserverSize {
    constructor(token, inline, block) {
      if (token !== TOKEN) illegal();
      hidden.set(this, [inline, block]);
    }
    get inlineSize() { return hidden.get(this)[0]; }
    get blockSize() { return hidden.get(this)[1]; }
  }
  def(ResizeObserverSize.prototype, Symbol.toStringTag, { value: 'ResizeObserverSize', enumerable: false });
  class ResizeObserverEntry {
    constructor(token, init) {
      if (token !== TOKEN) illegal();
      hidden.set(this, init);
    }
  }
  for (const name of ['target', 'contentRect', 'borderBoxSize', 'contentBoxSize', 'devicePixelContentBoxSize']) {
    getter(ResizeObserverEntry.prototype, name, function () {
      const s = hidden.get(this);
      if (!s || !('contentRect' in s)) throw new TypeError('Illegal invocation');
      return s[name];
    });
  }
  def(ResizeObserverEntry.prototype, Symbol.toStringTag, { value: 'ResizeObserverEntry', enumerable: false });
  const BOXES = ['content-box', 'border-box', 'device-pixel-content-box'];
  class ResizeObserver {
    constructor(callback) {
      if (typeof callback !== 'function') throw new TypeError("Failed to construct 'ResizeObserver': The callback provided as parameter 1 is not a function.");
      // targets: target -> { box, last: [inline, block] }
      hidden.set(this, { kind: 'ro', callback, targets: new Map(), active: [], skipped: false });
      N.observerTargets(this, 1, []);
    }
    observe(target, options) {
      const s = roState(this);
      if (!isElement(target)) throw new TypeError("Failed to execute 'observe' on 'ResizeObserver': parameter 1 is not of type 'Element'.");
      let box = 'content-box';
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object') throw new TypeError("Failed to execute 'observe' on 'ResizeObserver': The provided value is not of type 'ResizeObserverOptions'.");
        if (options.box !== undefined) {
          box = String(options.box);
          if (!BOXES.includes(box)) throw new TypeError(`Failed to execute 'observe' on 'ResizeObserver': Failed to read the 'box' property from 'ResizeObserverOptions': The provided value '${box}' is not a valid enum value of type ResizeObserverBoxOptions.`);
        }
      }
      // Observing again with the same box changes nothing (as in
      // browsers); another box starts a new observation.
      const existing = s.targets.get(target);
      if (existing && existing.box === box) return;
      s.targets.delete(target);
      // The last reported size starts at -1 x -1: every observation
      // starts with a notification, also for 0 x 0 and unrendered targets.
      s.targets.set(target, { box, last: [-1, -1] });
      N.observerTarget(this, 1, target, true);
    }
    unobserve(target) {
      const s = roState(this);
      if (!isElement(target)) throw new TypeError("Failed to execute 'unobserve' on 'ResizeObserver': parameter 1 is not of type 'Element'.");
      if (s.targets.delete(target)) N.observerTarget(this, 1, target, false);
    }
    disconnect() {
      const s = roState(this);
      s.targets.clear();
      s.active = [];
      N.observerTargets(this, 1, []);
    }
  }
  def(ResizeObserver.prototype, Symbol.toStringTag, { value: 'ResizeObserver', enumerable: false });
  global('ResizeObserver', ResizeObserver);
  global('ResizeObserverEntry', ResizeObserverEntry);
  global('ResizeObserverSize', ResizeObserverSize);

  // SVG graphics elements without a CSS box measure their bounding box.
  const svgBox = (el) => el.namespaceURI === 'http://www.w3.org/2000/svg'
    && !(el.localName === 'svg' && !el.ownerSVGElement)
    && typeof el.getBBox === 'function';
  // Sizes of each target: { border, content: [x, y, w, h], device } or
  // null (not rendered: 0x0).
  function measure(targets) {
    const out = new Array(targets.length).fill(null);
    const boxes = [];
    const at = [];
    for (let i = 0; i < targets.length; i++) {
      const t = targets[i];
      if (svgBox(t)) {
        if (!t.isConnected) continue;
        let b;
        try { b = t.getBBox(); } catch (e) { continue; }
        const dpr = (N.viewport()[2] || 1) * (N.svgGeometry(t, 5) || 1);
        out[i] = { border: [b.width, b.height], content: [0, 0, b.width, b.height], device: [b.width * dpr, b.height * dpr], svg: true };
      } else {
        boxes.push(t);
        at.push(i);
      }
    }
    if (boxes.length) {
      const sizes = N.boxSizes(boxes);
      for (let k = 0; k < boxes.length; k++) {
        const z = sizes[k];
        if (z) out[at[k]] = { border: [z[0], z[1]], content: [z[2], z[3], z[4], z[5]], device: [z[6], z[7]] };
      }
    }
    return out;
  }
  const sizeFor = (m, box) => {
    if (!m) return [0, 0];
    if (box === 'border-box') return m.border;
    if (box === 'device-pixel-content-box') return m.device;
    return [m.content[2], m.content[3]];
  };
  function depthOf(node) {
    let d = 0;
    for (let n = node; n; d++) {
      n = n.parentNode || (G.ShadowRoot && n instanceof G.ShadowRoot ? n.host : null);
    }
    return d;
  }
  // "Gather active resize observations at depth"; returns whether any
  // are active.
  function gatherResize(observers, depth) {
    let any = false;
    // One measurement of every target of every observer.
    const all = new Set();
    for (const o of observers) {
      const s = hidden.get(o);
      s.active = [];
      s.skipped = false;
      for (const t of s.targets.keys()) all.add(t);
    }
    if (all.size === 0) return false;
    const list = [...all];
    const measured = measure(list);
    const sizes = new Map();
    for (let i = 0; i < list.length; i++) sizes.set(list[i], measured[i]);
    for (const o of observers) {
      const s = hidden.get(o);
      for (const [target, obs] of s.targets) {
        const m = sizes.get(target);
        const size = sizeFor(m, obs.box);
        if (size[0] === obs.last[0] && size[1] === obs.last[1]) continue;
        if (depthOf(target) > depth) {
          s.active.push([target, obs, m]);
          any = true;
        } else {
          s.skipped = true;
        }
      }
    }
    return any;
  }
  // "Broadcast active resize observations"; returns the shallowest
  // depth broadcast.
  function broadcastResize(observers) {
    let shallowest = Infinity;
    for (const o of observers) {
      const s = hidden.get(o);
      if (!s.active.length) continue;
      const entries = [];
      for (const [target, obs, m] of s.active) {
        // Sizes are logical: vertical writing modes swap them.
        let vertical = false;
        if (m && !m.svg) {
          const wm = N.styleProp(target, null, false, 'writing-mode');
          vertical = typeof wm === 'string' && (wm.startsWith('vertical') || wm.startsWith('sideways'));
        }
        const size = (v) => Object.freeze([vertical
          ? new ResizeObserverSize(TOKEN, v[1], v[0])
          : new ResizeObserverSize(TOKEN, v[0], v[1])]);
        const content = m ? m.content : [0, 0, 0, 0];
        const border = m ? m.border : [0, 0];
        const device = m ? m.device : [0, 0];
        entries.push(new ResizeObserverEntry(TOKEN, {
          target,
          contentRect: new DOMRectReadOnly(content[0], content[1], content[2], content[3]),
          contentBoxSize: size([content[2], content[3]]),
          borderBoxSize: size(border),
          devicePixelContentBoxSize: size(device),
        }));
        obs.last = sizeFor(m, obs.box);
        shallowest = Math.min(shallowest, depthOf(target));
      }
      s.active = [];
      try {
        s.callback.call(o, entries, o);
      } catch (e) {
        reportCallbackError.call(G, e);
      }
      N.microtasks();
    }
    return shallowest;
  }
  function updateResize() {
    let depth = 0;
    let observers = N.observers(1);
    while (gatherResize(observers, depth)) {
      depth = broadcastResize(observers);
      observers = N.observers(1);
    }
    if (observers.some((o) => hidden.get(o).skipped)) N.observerLoopError();
  }

  N.observerHook(function (phase) {
    if (phase === 'resize') updateResize();
    else updateIntersections();
  });
  // An element scrolled (by a script): intersections may have changed.
  // (Document scrolls and layout changes come from the embedder.)
  G.addEventListener('scroll', () => N.observationsDue(), { passive: true, capture: true });

  if (G.Performance) {
    const PP = Performance.prototype;
    for (const name of ['mark', 'measure', 'clearMarks', 'clearMeasures', 'clearResourceTimings', 'setResourceTimingBufferSize']) {
      if (!(name in PP)) method(PP, name, function () {});
    }
    for (const name of ['getEntries', 'getEntriesByName', 'getEntriesByType']) {
      if (!(name in PP)) method(PP, name, function () { return []; });
    }
  }

  // HTMLHyperlinkElementUtils (<a>, <area>): URL components of `href`.
  for (const C of [G.HTMLAnchorElement, G.HTMLAreaElement]) {
    if (!C) continue;
    const P = C.prototype;
    for (const k of ['protocol', 'username', 'password', 'host', 'hostname', 'port', 'pathname', 'search', 'hash']) {
      getter(P, k, function () {
        const abs = this.hasAttribute('href') ? N.resolve(this.getAttribute('href')) : null;
        const parts = abs === null ? null : N.parseUrl(abs);
        if (!parts) return k === 'protocol' ? ':' : '';
        return parts[URL_PARTS.indexOf(k)];
      }, function (v) {
        const href = N.resolve(this.getAttribute('href') || '');
        if (href === null) return;
        const parts = N.setUrlPart(href, k, String(v));
        if (parts) this.setAttribute('href', parts[0]);
      });
    }
    getter(P, 'origin', function () {
      const abs = this.hasAttribute('href') ? N.resolve(this.getAttribute('href')) : null;
      const parts = abs === null ? null : N.parseUrl(abs);
      return parts ? parts[10] : '';
    });
    // The stringifier `href`: the resolved URL, or the attribute as is.
    const href = function () {
      const v = this.getAttribute('href');
      if (v === null) return '';
      const abs = N.resolve(v);
      return abs === null ? v : abs;
    };
    getter(P, 'href', href, function (v) { this.setAttribute('href', String(v)); });
    method(P, 'toString', function toString() { return href.call(this); });
  }

  // Table DOM (HTMLTableElement / Section / Row): row and cell helpers.
  // Collections are static arrays (not live HTMLCollections).
  const isTag = (n, t) => n && n.nodeType === 1 && n.localName === t && n.namespaceURI === 'http://www.w3.org/1999/xhtml';
  const kids = (el, tags) => Array.prototype.filter.call(el.children, (c) => tags.some((t) => isTag(c, t)));
  function tableRows(table) {
    const out = [];
    for (const c of kids(table, ['thead'])) out.push(...kids(c, ['tr']));
    for (const c of table.children) {
      if (isTag(c, 'tr')) out.push(c);
      else if (isTag(c, 'tbody')) out.push(...kids(c, ['tr']));
    }
    for (const c of kids(table, ['tfoot'])) out.push(...kids(c, ['tr']));
    return out;
  }
  function insertRowIn(parent, rows, index) {
    index = index === undefined ? -1 : index | 0;
    if (index < -1 || index > rows.length) throw domError('The index provided is outside the range of rows.', 'IndexSizeError');
    const tr = parent.ownerDocument.createElement('tr');
    if (index === -1 || index === rows.length) {
      const last = rows[rows.length - 1];
      (last ? last.parentNode : parent).appendChild(tr);
    } else rows[index].parentNode.insertBefore(tr, rows[index]);
    return tr;
  }
  function deleteRowIn(rows, index) {
    index = index | 0;
    if (index === -1) index = rows.length - 1;
    if (index < 0 || index >= rows.length) {
      if (rows.length === 0 && index === -1) return;
      throw domError('The index provided is outside the range of rows.', 'IndexSizeError');
    }
    rows[index].remove();
  }
  if (G.HTMLTableElement) {
    const TP = HTMLTableElement.prototype;
    getter(TP, 'rows', function () { return tableRows(this); });
    getter(TP, 'tBodies', function () { return kids(this, ['tbody']); });
    getter(TP, 'tHead', function () { return kids(this, ['thead'])[0] || null; });
    getter(TP, 'tFoot', function () { return kids(this, ['tfoot'])[0] || null; });
    getter(TP, 'caption', function () { return kids(this, ['caption'])[0] || null; });
    method(TP, 'insertRow', function insertRow(index) {
      const rows = tableRows(this);
      if (rows.length === 0) {
        let body = kids(this, ['tbody']).pop();
        if (!body) body = this.appendChild(this.ownerDocument.createElement('tbody'));
        return body.appendChild(this.ownerDocument.createElement('tr'));
      }
      return insertRowIn(this, rows, index);
    });
    method(TP, 'deleteRow', function deleteRow(index) { deleteRowIn(tableRows(this), index); });
    method(TP, 'createTBody', function createTBody() {
      const b = this.ownerDocument.createElement('tbody');
      const last = kids(this, ['tbody']).pop();
      this.insertBefore(b, last ? last.nextSibling : null);
      return b;
    });
    for (const [name, tag] of [['THead', 'thead'], ['TFoot', 'tfoot'], ['Caption', 'caption']]) {
      method(TP, 'create' + name, function () {
        let e = kids(this, [tag])[0];
        if (!e) {
          e = this.ownerDocument.createElement(tag);
          this.insertBefore(e, tag === 'caption' ? this.firstChild : tag === 'thead' ? kids(this, ['tbody', 'tr', 'tfoot'])[0] || null : null);
        }
        return e;
      });
      method(TP, 'delete' + name, function () {
        const e = kids(this, [tag])[0];
        if (e) e.remove();
      });
    }
  }
  if (G.HTMLTableSectionElement) {
    const SP = HTMLTableSectionElement.prototype;
    getter(SP, 'rows', function () { return kids(this, ['tr']); });
    method(SP, 'insertRow', function insertRow(index) { return insertRowIn(this, kids(this, ['tr']), index); });
    method(SP, 'deleteRow', function deleteRow(index) { deleteRowIn(kids(this, ['tr']), index); });
  }
  if (G.HTMLTableRowElement) {
    const RP = HTMLTableRowElement.prototype;
    getter(RP, 'cells', function () { return kids(this, ['td', 'th']); });
    getter(RP, 'rowIndex', function () {
      let t = this.parentNode;
      if (t && !isTag(t, 'table')) t = t.parentNode;
      return t && isTag(t, 'table') ? tableRows(t).indexOf(this) : -1;
    });
    getter(RP, 'sectionRowIndex', function () {
      const p = this.parentNode;
      return p ? kids(p, ['tr']).indexOf(this) : -1;
    });
    method(RP, 'insertCell', function insertCell(index) {
      const cells = kids(this, ['td', 'th']);
      index = index === undefined ? -1 : index | 0;
      if (index < -1 || index > cells.length) throw domError('The index provided is outside the range of cells.', 'IndexSizeError');
      const td = this.ownerDocument.createElement('td');
      this.insertBefore(td, index === -1 || index === cells.length ? null : cells[index]);
      return td;
    });
    method(RP, 'deleteCell', function deleteCell(index) {
      const cells = kids(this, ['td', 'th']);
      index = index | 0;
      if (index === -1) index = cells.length - 1;
      if (index < 0 || index >= cells.length) {
        if (cells.length === 0 && index === -1) return;
        throw domError('The index provided is outside the range of cells.', 'IndexSizeError');
      }
      cells[index].remove();
    });
  }
  if (G.HTMLTableCellElement) {
    getter(HTMLTableCellElement.prototype, 'cellIndex', function () {
      const p = this.parentNode;
      return p && isTag(p, 'tr') ? kids(p, ['td', 'th']).indexOf(this) : -1;
    });
  }


  // ------------------------------------------------------------ traversal
  // NodeFilter, TreeWalker and NodeIterator (DOM §6).

  if (!G.NodeFilter) {
    // (The object of a callback interface: a function that throws.)
    const NodeFilter = Object.defineProperty(() => illegal(), 'name', { value: 'NodeFilter' });
    const CONSTANTS = {
      FILTER_ACCEPT: 1, FILTER_REJECT: 2, FILTER_SKIP: 3,
      SHOW_ALL: 0xFFFFFFFF, SHOW_ELEMENT: 0x1, SHOW_ATTRIBUTE: 0x2, SHOW_TEXT: 0x4,
      SHOW_CDATA_SECTION: 0x8, SHOW_ENTITY_REFERENCE: 0x10, SHOW_ENTITY: 0x20,
      SHOW_PROCESSING_INSTRUCTION: 0x40, SHOW_COMMENT: 0x80, SHOW_DOCUMENT: 0x100,
      SHOW_DOCUMENT_TYPE: 0x200, SHOW_DOCUMENT_FRAGMENT: 0x400, SHOW_NOTATION: 0x800,
    };
    for (const k in CONSTANTS) Object.defineProperty(NodeFilter, k, { value: CONSTANTS[k], enumerable: true });
    global('NodeFilter', NodeFilter);
    const travState = new WeakMap();
    // "Filter" a node: whatToShow, then the callback (re-entrancy guarded).
    const filterNode = (t, node) => {
      const st = travState.get(t);
      if (st.active) throw domError('Recursive filter invocation.', 'InvalidStateError');
      const n = node.nodeType - 1;
      if (!((st.whatToShow >>> n) & 1)) return 3;
      if (st.filter === null || st.filter === undefined) return 1;
      st.active = true;
      try {
        const f = st.filter;
        const r = typeof f === 'function' ? f.call(undefined, node) : f.acceptNode(node);
        return +r;
      } finally {
        st.active = false;
      }
    };
    const make = (C, root, whatToShow, filter) => {
      if (!N.isNode(root)) throw new TypeError("parameter 1 is not of type 'Node'.");
      const o = Object.create(C.prototype);
      travState.set(o, {
        root, whatToShow: whatToShow === undefined ? 0xFFFFFFFF : whatToShow >>> 0,
        filter: filter === undefined ? null : filter, active: false, current: root,
        // NodeIterator: the reference and pointer flag live in the DOM,
        // which moves them when nodes are removed.
        live: C === NodeIterator ? N.iterNew(root) : null,
      });
      return o;
    };
    class TreeWalker {
      constructor() { illegal(); }
      get root() { return travState.get(this).root; }
      get whatToShow() { return travState.get(this).whatToShow; }
      get filter() { return travState.get(this).filter; }
      get currentNode() { return travState.get(this).current; }
      set currentNode(n) {
        if (!N.isNode(n)) throw new TypeError("The provided value is not of type 'Node'.");
        travState.get(this).current = n;
      }
      parentNode() {
        const st = travState.get(this);
        let node = st.current;
        while (node && node !== st.root) {
          node = node.parentNode;
          if (node && filterNode(this, node) === 1) {
            st.current = node;
            return node;
          }
        }
        return null;
      }
      firstChild() { return walkChildren(this, true); }
      lastChild() { return walkChildren(this, false); }
      nextSibling() { return walkSiblings(this, true); }
      previousSibling() { return walkSiblings(this, false); }
      previousNode() {
        const st = travState.get(this);
        let node = st.current;
        while (node !== st.root) {
          let sib = node.previousSibling;
          while (sib) {
            node = sib;
            let r = filterNode(this, node);
            while (r !== 2 && node.lastChild) {
              node = node.lastChild;
              r = filterNode(this, node);
            }
            if (r === 1) { st.current = node; return node; }
            sib = node.previousSibling;
          }
          if (node === st.root || !node.parentNode) return null;
          node = node.parentNode;
          if (filterNode(this, node) === 1) { st.current = node; return node; }
        }
        return null;
      }
      nextNode() {
        const st = travState.get(this);
        let node = st.current;
        let r = 1;
        for (;;) {
          while (r !== 2 && node.firstChild) {
            node = node.firstChild;
            r = filterNode(this, node);
            if (r === 1) { st.current = node; return node; }
          }
          let tmp = node;
          let found = false;
          while (tmp) {
            if (tmp === st.root) return null;
            if (tmp.nextSibling) { node = tmp.nextSibling; found = true; break; }
            tmp = tmp.parentNode;
          }
          if (!found) return null;
          r = filterNode(this, node);
          if (r === 1) { st.current = node; return node; }
        }
      }
    }
    const walkChildren = (t, first) => {
      const st = travState.get(t);
      let node = first ? st.current.firstChild : st.current.lastChild;
      while (node) {
        const r = filterNode(t, node);
        if (r === 1) { st.current = node; return node; }
        if (r === 3) {
          const child = first ? node.firstChild : node.lastChild;
          if (child) { node = child; continue; }
        }
        let advanced = false;
        while (node) {
          const sib = first ? node.nextSibling : node.previousSibling;
          if (sib) { node = sib; advanced = true; break; }
          const parent = node.parentNode;
          if (!parent || parent === st.root || parent === st.current) return null;
          node = parent;
        }
        if (!advanced) return null;
      }
      return null;
    };
    const walkSiblings = (t, next) => {
      const st = travState.get(t);
      let node = st.current;
      if (node === st.root) return null;
      for (;;) {
        let sib = next ? node.nextSibling : node.previousSibling;
        while (sib) {
          node = sib;
          const r = filterNode(t, node);
          if (r === 1) { st.current = node; return node; }
          sib = next ? node.firstChild : node.lastChild;
          if (r === 2 || !sib) sib = next ? node.nextSibling : node.previousSibling;
        }
        node = node.parentNode;
        if (!node || node === st.root) return null;
        if (filterNode(t, node) === 1) return null;
      }
    };
    class NodeIterator {
      constructor() { illegal(); }
      get root() { return travState.get(this).root; }
      get referenceNode() { return N.iterGet(travState.get(this).live, false)[0]; }
      get pointerBeforeReferenceNode() { return N.iterGet(travState.get(this).live, false)[1]; }
      get whatToShow() { return travState.get(this).whatToShow; }
      get filter() { return travState.get(this).filter; }
      nextNode() { return iterate(this, true); }
      previousNode() { return iterate(this, false); }
      detach() {}
    }
    const iterate = (t, next) => {
      const st = travState.get(t);
      let [node, before] = N.iterGet(st.live, false);
      const following = (n) => {
        if (n.firstChild) return n.firstChild;
        for (let x = n; x && x !== st.root; x = x.parentNode) {
          if (x.nextSibling) return x.nextSibling;
        }
        return null;
      };
      const preceding = (n) => {
        if (n === st.root) return null;
        let p = n.previousSibling;
        if (!p) return n.parentNode;
        while (p.lastChild) p = p.lastChild;
        return p;
      };
      // The node being filtered is tracked by the DOM too: a filter that
      // removes it moves it like the reference (as Blink and WebKit do).
      let result;
      try {
        for (;;) {
          if (next) {
            if (!before) {
              node = following(node);
              if (!node) return null;
            } else before = false;
          } else if (before) {
            node = preceding(node);
            if (!node) return null;
          } else before = true;
          N.iterSet(st.live, true, node, before);
          const provisional = node;
          const r = filterNode(t, node);
          [node, before] = N.iterGet(st.live, true);
          if (r === 1) { result = provisional; break; }
        }
      } finally {
        N.iterSet(st.live, true, null, false);
      }
      N.iterSet(st.live, false, node, before);
      return result;
    };
    global('TreeWalker', TreeWalker);
    global('NodeIterator', NodeIterator);
    method(DP, 'createTreeWalker', function createTreeWalker(root, whatToShow, filter) {
      return make(TreeWalker, root, whatToShow, filter);
    });
    method(DP, 'createNodeIterator', function createNodeIterator(root, whatToShow, filter) {
      return make(NodeIterator, root, whatToShow, filter);
    });
  }

  // HTMLElement.hidden ((boolean or double or DOMString)?) and crossOrigin.
  getter(HP, 'hidden', function () {
    const v = this.getAttribute('hidden');
    if (v === null) return false;
    return v.toLowerCase() === 'until-found' ? 'until-found' : true;
  }, function (v) {
    if (typeof v === 'string' && v.toLowerCase() === 'until-found') this.setAttribute('hidden', 'until-found');
    else if (v === null || v === undefined || v === false || v === 0 || v === '' || Number.isNaN(v)) this.removeAttribute('hidden');
    else this.setAttribute('hidden', '');
  });
  for (const name of ['HTMLScriptElement', 'HTMLLinkElement', 'HTMLImageElement', 'HTMLMediaElement']) {
    const C = G[name];
    if (!C) continue;
    getter(C.prototype, 'crossOrigin', function () {
      const v = this.getAttribute('crossorigin');
      if (v === null) return null;
      return v.toLowerCase() === 'use-credentials' ? 'use-credentials' : 'anonymous';
    }, function (v) {
      if (v === null) this.removeAttribute('crossorigin');
      else this.setAttribute('crossorigin', String(v));
    });
  }

  // ------------------------------------------- constructable stylesheets
  // CSSStyleSheet (constructable, CSSOM §6.1.2) and adoptedStyleSheets on
  // documents and shadow roots; the adopted texts are handed to the style
  // system through N.adoptSheets.
  if (typeof G.CSSStyleSheet !== 'function') {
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
    // with the copy in compat.js, for the sheets of elements.)
    // Unknown at-rules (misspelt names), invalid `@custom-media` and
    // invalid `@property` rules are dropped by the parser: they are not in
    // the CSSOM, and insertRule() rejects them. (`@charset` is never in
    // the CSSOM.)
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
    const knownAtRule = (r) => {
      if (r[0] !== '@') return true;
      const m = /^@([-\w]+)/.exec(r);
      if (!m) return false;
      const name = m[1].toLowerCase().replace(/^-(webkit|moz|o|ms)-/, '');
      if (!KNOWN_AT_RULES.has(name)) return false;
      if (name === 'custom-media') return customMediaValid(r);
      return name !== 'property' || N.cssPropertyRule(r) !== null;
    };
    const splitRules = (text, whole = false) => {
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
      return out.filter((r) => r.length && knownAtRule(r));
    };
    const sheets = new WeakMap();
    const state = (s) => {
      const st = sheets.get(s);
      if (!st) throw new TypeError('Illegal invocation');
      return st;
    };
    const adopted = new WeakMap();
    const push = (owner) => N.adoptSheets(owner, (adopted.get(owner) || []).filter((s) => !state(s).disabled).map((s) => state(s).rules.join('\n')));
    const changed = (s) => { state(s).plist = null; for (const o of state(s).owners) push(o); };
    class CSSRule {
      constructor(text) { hidden.set(this, text); }
      get cssText() { return hidden.get(this); }
      get type() { return 1; }
    }
    class CSSStyleSheet {
      constructor(options = {}) {
        sheets.set(this, { rules: [], owners: new Set(), disabled: !!options.disabled, media: String(options.media || '') });
      }
      get cssRules() {
        const st = state(this);
        if (!st.plist) st.plist = st.rules.map((r) => new CSSRule(r));
        return st.plist;
      }
      get rules() { return this.cssRules; }
      get disabled() { return state(this).disabled; }
      set disabled(v) { state(this).disabled = !!v; changed(this); }
      get type() { return 'text/css'; }
      get href() { return null; }
      get ownerNode() { return null; }
      get ownerRule() { return null; }
      get parentStyleSheet() { return null; }
      get title() { return null; }
      get media() { const m = state(this).media; return { mediaText: m, length: m ? 1 : 0, toString: () => m }; }
      replaceSync(text) { state(this).rules = splitRules(String(text)).filter((r) => !/^@import\b/i.test(r)); changed(this); }
      replace(text) {
        try { this.replaceSync(text); } catch (e) { return Promise.reject(e); }
        return Promise.resolve(this);
      }
      insertRule(rule, index = 0) {
        const st = state(this);
        index = index >>> 0;
        if (index > st.rules.length) throw domError('The index is out of range.', 'IndexSizeError');
        const parts = splitRules(String(rule), true);
        if (parts.length !== 1) throw domError('Failed to parse the rule.', 'SyntaxError');
        st.rules.splice(index, 0, parts[0]);
        changed(this);
        return index;
      }
      deleteRule(index) {
        const st = state(this);
        index = index >>> 0;
        if (index >= st.rules.length) throw domError('The index is out of range.', 'IndexSizeError');
        st.rules.splice(index, 1);
        changed(this);
      }
      addRule(selector, style, index) {
        return this.insertRule(selector + '{' + style + '}', index === undefined ? state(this).rules.length : index);
      }
      removeRule(index) { this.deleteRule(index === undefined ? 0 : index); }
    }
    global('CSSStyleSheet', CSSStyleSheet);
    global('CSSRule', CSSRule);
    // The state of constructed sheets, for the CSSOM rule objects of
    // compat.js (which takes this and deletes it before any page script).
    Object.defineProperty(G, '__rustomiumConstructedSheets', {
      value: { state: (s) => sheets.get(s) || null, changed },
      configurable: true, enumerable: false, writable: false,
    });
    // adoptedStyleSheets is an ObservableArray: in-place changes
    // (`push`, `splice`, index writes) adopt the sheets too.
    const current = new WeakMap();
    const sync = (owner) => {
      for (const s of current.get(owner) || []) state(s).owners.delete(owner);
      const list = (adopted.get(owner) || []).filter((s) => s instanceof CSSStyleSheet);
      for (const s of list) state(s).owners.add(owner);
      current.set(owner, list);
      push(owner);
    };
    const observable = new WeakMap();
    const view = (owner) => {
      let p = observable.get(owner);
      if (!p) {
        const list = [];
        adopted.set(owner, list);
        p = new Proxy(list, {
          set(t, k, v) {
            if (typeof k === 'string' && /^\d+$/.test(k) && !(v instanceof CSSStyleSheet)) {
              throw new TypeError("Failed to set an indexed property on 'adoptedStyleSheets': not a CSSStyleSheet");
            }
            t[k] = v;
            sync(owner);
            return true;
          },
          deleteProperty(t, k) {
            delete t[k];
            sync(owner);
            return true;
          },
        });
        observable.set(owner, p);
      }
      return p;
    };
    const adoptedDesc = {
      get() { return view(this); },
      set(v) {
        const list = Array.from(v);
        for (const s of list) {
          if (!(s instanceof CSSStyleSheet)) throw new TypeError("Failed to set 'adoptedStyleSheets': not a CSSStyleSheet");
        }
        view(this);
        const target = adopted.get(this);
        target.length = 0;
        target.push(...list);
        sync(this);
      },
    };
    if (G.ShadowRoot) def(ShadowRoot.prototype, 'adoptedStyleSheets', adoptedDesc);
    def(Document.prototype, 'adoptedStyleSheets', adoptedDesc);
  }
})
