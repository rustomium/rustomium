// Web Animations (https://drafts.csswg.org/web-animations-1/ and -2/) with
// scroll and view timelines (https://drafts.csswg.org/scroll-animations-1/):
// the timing state of the animations lives here, their effects run on the
// engine's timeline (`N.setAnimation`), as those of CSS animations and
// transitions do, which `getAnimations()` shows (`N.cssAnimations`).
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Element) return;
  const hidden = new WeakMap();
  const of = (o) => {
    const s = hidden.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const define = (o, d) => Object.defineProperties(o, Object.fromEntries(
    Object.entries(Object.getOwnPropertyDescriptors(d)).map(([k, v]) => [k, Object.assign(v, { enumerable: true })])));
  const expose = (name, C) => {
    Object.defineProperty(C, 'name', { value: name, configurable: true });
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };
  const fail = (what) => { throw new TypeError(what); };
  const invalidState = (what) => { throw new DOMException(what, 'InvalidStateError'); };
  const need = (n, count, what) => {
    if (n < count) fail(`${what}: ${count} argument${count > 1 ? 's' : ''} required, but only ${n} present`);
  };
  const double = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) fail('The value is not a finite number');
    return n;
  };
  const oneOf = (v, list) => {
    v = String(v);
    if (!list.includes(v)) fail(`Not one of ${list.join(', ')}: ${v}`);
    return v;
  };
  const dictionary = (v) => {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') fail('Not a dictionary');
    return v;
  };
  // (Of any realm.)
  const isElement = (v) => typeof v === 'object' && v !== null && v.nodeType === 1;
  const settled = Promise.resolve();
  const microtask = (f) => { Promise.prototype.then.call(settled, f); };
  const { setTimeout, clearTimeout, requestAnimationFrame } = G;

  // ------------------------------------------------------------ time
  // The time as scripts see it: read once per task (until the next
  // microtask checkpoint), as timelines only move between tasks. Setting
  // currentTime and reading the computed style in one task then agree
  // exactly; the engine gets the same time.
  let frozen = null;
  let places = null; // of the progress timelines, by their keys
  const thaw = () => { frozen = places = null; };
  const now = () => {
    if (frozen === null) {
      frozen = G.performance ? performance.now() : 0;
      microtask(thaw);
    }
    return frozen;
  };
  // A time on the document's timeline as the engine counts it, whose clock
  // starts when the document is there and not when it was asked for.
  const toClock = (t) => t + N.clockOrigin();
  // Animations with something to do at the next frame (pending play or
  // pause, events), done sooner or later also while no frame is drawn.
  const waiting = new Set();
  const events = [];
  let frame = 0, late = 0;
  const wake = () => {
    if (frame) return;
    frame = requestAnimationFrame(flush);
    late = setTimeout(flush, 250);
  };
  const flush = () => {
    if (!frame) return;
    G.cancelAnimationFrame(frame);
    clearTimeout(late);
    frame = late = 0;
    thaw();
    const list = Array.from(waiting);
    waiting.clear();
    for (const a of list) runPending(a);
    settled.then(sendEvents);
  };
  const sendEvents = () => {
    const list = events.splice(0);
    // (By their time on the timeline, cancellations first.)
    const when = (e) => (e.at === null ? -Infinity : Math.round(e.at * 1000));
    list.sort((x, y) => when(x) - when(y) || order(x.animation) - order(y.animation));
    for (const e of list) {
      e.animation.dispatchEvent(new AnimationPlaybackEvent(e.type, { currentTime: e.currentTime, timelineTime: e.timelineTime }));
    }
  };
  const announce = (animation, type, currentTime, at) => {
    const s = of(animation);
    const t = timelineTime(s);
    events.push({
      animation, type, currentTime: numberish(s, currentTime), timelineTime: numberish(s, t),
      at: isProgress(s.timeline) ? null : at === undefined ? t : at,
    });
    wake();
  };
  const order = (a) => of(a).serial;

  // ------------------------------------------------------------ timelines
  const MAKE = {};
  class AnimationTimeline {
    constructor(token) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, {});
    }
  }
  const percent = (v) => new G.CSSUnitValue(v, 'percent');
  const px = (v) => new G.CSSUnitValue(v, 'px');
  const isProgress = (t) => t instanceof ScrollTimeline;
  define(AnimationTimeline.prototype, {
    get currentTime() {
      const s = of(this);
      if (!isProgress(this)) return active(this) ? now() - s.origin : null;
      const p = place(this);
      return p ? percent(part(p)) : null;
    },
    get duration() { of(this); return isProgress(this) ? percent(100) : null; },
  });
  const active = (t) => of(t).document === G.document || !!(of(t).document && of(t).document.defaultView);
  class DocumentTimeline extends AnimationTimeline {
    constructor(options) {
      options = dictionary(options);
      const origin = options.originTime === undefined ? 0 : double(options.originTime);
      super(MAKE);
      Object.assign(of(this), { origin, document: G.document });
    }
  }
  const documentTimeline = new DocumentTimeline();
  const AXES = ['block', 'inline', 'x', 'y'];
  class ScrollTimeline extends AnimationTimeline {
    constructor(options, token, state) {
      if (token === MAKE) {
        super(MAKE);
        Object.assign(of(this), state);
        return;
      }
      options = dictionary(options);
      const axis = options.axis === undefined ? 'block' : oneOf(options.axis, AXES);
      let { source } = options;
      if (source === undefined) source = G.document.scrollingElement || G.document.documentElement;
      else if (source !== null && !isElement(source)) fail('The source is not an element');
      super(MAKE);
      Object.assign(of(this), { source: source || null, axis });
    }
  }
  define(ScrollTimeline.prototype, {
    get source() { return sourceOf(this); },
    get axis() { return of(this).axis; },
  });
  class ViewTimeline extends ScrollTimeline {
    constructor(options, token, state) {
      if (token === MAKE) {
        super(null, MAKE, state);
        return;
      }
      need(arguments.length, 1, "Failed to construct 'ViewTimeline'");
      options = dictionary(options);
      const axis = options.axis === undefined ? 'block' : oneOf(options.axis, AXES);
      const inset = options.inset === undefined ? 'auto' : insetText(options.inset);
      const { subject } = options;
      if (!isElement(subject)) fail('The subject is not an element');
      super(null, MAKE, { axis, subject, inset });
    }
  }
  const documentScroller = () => G.document.scrollingElement || G.document.documentElement;
  const sourceOf = (t) => {
    const s = of(t);
    if (!s.subject) return s.source;
    if (!s.subject.isConnected || !place(t)) return null;
    return N.nearestScroller(s.subject) || documentScroller();
  };
  define(ViewTimeline.prototype, {
    get subject() { return of(this).subject; },
    get startOffset() { const p = place(this); return p ? px(p[1]) : null; },
    get endOffset() { const p = place(this); return p ? px(p[2]) : null; },
  });
  const LENGTH = /^[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?(%|px|in|cm|mm|q|pt|pc|em|rem|ex|ch|lh|rlh|cap|ic|[sld]?v(w|h|i|b|min|max))$|^0$|^calc\(.*\)$/i;
  const insetText = (v) => {
    let parts;
    if (typeof v === 'object' && v !== null && typeof v[Symbol.iterator] === 'function') {
      parts = Array.from(v, (x) => {
        if (x === 'auto' || x instanceof G.CSSKeywordValue || x instanceof G.CSSNumericValue) return String(x);
        return fail('Not a CSS value');
      });
    } else {
      parts = String(v).trim().match(/calc\((?:[^()]|\([^()]*\))*\)|\S+/gi) || [];
    }
    if (!parts.length || parts.length > 2 || parts.some((p) => p !== 'auto' && !LENGTH.test(p))) fail('Not an inset');
    return parts.join(' ');
  };
  // Where a progress timeline stands, with the ends of an attachment range:
  // [offset, start, end, range start, range end, at an end], or undefined
  // while it is inactive. As one frame sees it.
  const place = (t, start = 'normal', end = 'normal') => {
    const s = of(t);
    if (!s.subject && !s.source) return undefined;
    now();
    places = places || new Map();
    let known = places.get(t);
    if (!known) places.set(t, known = new Map());
    const key = `${start}/${end}`;
    if (known.has(key)) return known.get(key);
    let at;
    const node = s.subject || s.source;
    if (node.isConnected) {
      // (The document scrolls in its own.)
      const from = !s.subject && node === documentScroller() ? G.document.documentElement : node;
      at = N.timelineProgress(s.subject ? [from, s.axis, s.inset] : [from, s.axis], start, end);
    }
    known.set(key, at);
    return at;
  };
  const part = (p) => (p[0] - p[1]) / (p[2] - p[1]) * 100;

  // ------------------------------------------------------------ keyframes
  const COMPOSITE = ['replace', 'add', 'accumulate', 'auto'];
  const easings = new Map();
  const easing = (v) => {
    v = String(v);
    let e = easings.get(v);
    if (e === undefined) {
      e = N.easing(v);
      if (e === undefined) fail(`Not an easing: ${v}`);
      if (easings.size < 500) easings.set(v, e);
    }
    return e;
  };
  let scratch = null;
  const style = () => scratch || (scratch = G.document.createElement('div').style);
  const cssNames = new Map();
  const STILL = /^(animation|transition)(-|$)|^(contain|direction|text-combine-upright|text-orientation|unicode-bidi|will-change|writing-mode)$/;
  // The CSS name of a keyframe's member, or null if it is none.
  const cssName = (k) => {
    let n = cssNames.get(k);
    if (n !== undefined) return n;
    if (k.startsWith('--')) n = k;
    else if (k === 'cssFloat') n = 'float';
    else if (k === 'cssOffset') n = 'offset';
    else if (k.includes('-') || k === 'float' || k === 'offset' || k === 'cssText' || k === 'length') n = null;
    else {
      n = k.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`);
      if (/^(webkit|moz|ms)-/.test(n)) n = `-${n}`;
      if (STILL.test(n) || !G.CSS.supports(n, 'initial')) n = null;
    }
    if (cssNames.size < 1000) cssNames.set(k, n);
    return n;
  };
  const idlName = (n) => (n.startsWith('--') ? n : n === 'float' ? 'cssFloat' : n === 'offset' ? 'cssOffset'
    : n.replace(/^-(?=[a-z])/, '').replace(/-([a-z])/g, (_, c) => c.toUpperCase()));
  const RANGES = ['cover', 'contain', 'entry', 'exit', 'entry-crossing', 'exit-crossing', 'scroll'];
  // An offset: null, a number, or { name, offset (a CSSNumericValue) }.
  const keyframeOffset = (v) => {
    if (v === null || v === undefined) return null;
    if (typeof v === 'number') return double(v);
    if (typeof v === 'object') {
      if (v instanceof G.CSSNumericValue) return v.to('percent').value / 100;
      if (v.rangeName !== undefined || v.offset !== undefined) {
        const name = oneOf(v.rangeName, RANGES);
        const offset = v.offset === undefined ? percent(0) : v.offset;
        if (!(offset instanceof G.CSSNumericValue)) fail('Not a CSSNumericValue');
        return { name, offset };
      }
      return double(v);
    }
    const text = String(v).trim();
    const m = /^([a-z-]+)\s+(\S.*)$/i.exec(text);
    if (m && RANGES.includes(m[1].toLowerCase())) {
      const p = /%\s*\)?$/.test(m[2]) ? numeric(m[2]) : null;
      if (!p) fail(`Not an offset: ${text}`);
      return { name: m[1].toLowerCase(), offset: p };
    }
    if (/%$|\)$/.test(text)) {
      const p = numeric(text);
      if (!(p instanceof G.CSSUnitValue) || !/^(percent|number)$/.test(p.unit)) fail(`Not an offset: ${text}`);
      return p.unit === 'number' ? p.value : p.value / 100;
    }
    return double(v);
  };
  // A parsed length or percentage (of one unit where calc() gives one).
  const numeric = (text) => {
    let v;
    try { v = G.CSSNumericValue.parse(text); } catch (e) { return null; }
    if (v instanceof G.CSSUnitValue) return v;
    try {
      const s = v.toSum();
      return s.values.length === 1 ? s.values[0] : v;
    } catch (e) { return v; }
  };
  const isPlaced = (o) => typeof o === 'object' && o !== null;
  const iterable = (v) => {
    if (v === null || typeof v !== 'object' && typeof v !== 'function') return false;
    const f = v[Symbol.iterator];
    return f !== undefined && f !== null;
  };
  // The properties of a keyframe-like object, in order: [[css name, value]].
  const members = (o, read) => {
    const names = [];
    for (const k of Object.keys(o)) {
      if (k === 'offset' || k === 'easing' || k === 'composite') continue;
      const n = cssName(k);
      if (n) names.push([k, n]);
    }
    names.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    return names.map(([k, n]) => [n, read(o[k])]);
  };
  // The text of a keyframe's declarations: shorthands of logical sides come
  // before those of the physical ones, which win.
  const LOGICAL = /^(margin|padding|inset|scroll-margin|scroll-padding|border)-(inline|block)(-(color|style|width))?$/;
  const declarations = (props) => {
    const list = Array.from(props, ([k, v]) => `${k}:${v}`);
    const first = Array.from(props.keys(), (k) => LOGICAL.test(k));
    if (!first.includes(true)) return list.join(';');
    return [...list.filter((_, i) => first[i]), ...list.filter((_, i) => !first[i])].join(';');
  };
  const listOr = (convert) => (v) => (iterable(v) && typeof v !== 'string' ? Array.from(v, convert) : [convert(v)]);
  // "Process a keyframes argument" (§6.6.3): [{ offset, easing, composite,
  // props: Map(css name: text) }].
  const processKeyframes = (o) => {
    if (o === null || o === undefined) return [];
    if (typeof o !== 'object' && typeof o !== 'function') fail('The keyframes are not an object');
    const frames = [];
    const easingsRead = [];
    if (iterable(o)) {
      for (const k of o) {
        if (k !== null && k !== undefined && typeof k !== 'object' && typeof k !== 'function') fail('A keyframe is not an object');
        const d = k || {};
        const composite = d.composite === undefined ? 'auto' : oneOf(d.composite, COMPOSITE);
        const ease = d.easing === undefined ? 'linear' : String(d.easing);
        const offset = keyframeOffset(d.offset);
        frames.push({ offset, easing: ease, composite, props: new Map(members(d, String)) });
      }
      for (const f of frames) easingsRead.push(f.easing);
    } else {
      const composite = o.composite === undefined ? [] : listOr((v) => oneOf(v, COMPOSITE))(o.composite);
      const ease = o.easing === undefined ? [] : listOr(String)(o.easing);
      const offsets = o.offset === undefined ? [] : listOr(keyframeOffset)(o.offset);
      const at = new Map();
      for (const [name, values] of members(o, listOr(String))) {
        values.forEach((v, i) => {
          const offset = values.length === 1 ? 1 : i / (values.length - 1);
          let f = at.get(offset);
          if (!f) at.set(offset, f = { offset: null, computed: offset, easing: 'linear', composite: 'auto', props: new Map() });
          f.props.set(name, v);
        });
      }
      frames.push(...Array.from(at.values()).sort((a, b) => a.computed - b.computed));
      frames.forEach((f, i) => {
        if (i < offsets.length) f.offset = offsets[i];
        if (ease.length) f.easing = ease[i % ease.length];
        if (composite.length) f.composite = composite[i % composite.length];
        delete f.computed;
      });
      easingsRead.push(...ease);
    }
    let last = 0;
    for (const f of frames) {
      if (typeof f.offset !== 'number') continue;
      if (f.offset < last) fail('The keyframes are not sorted by offset');
      if (f.offset > 1) fail('An offset is out of range');
      last = f.offset;
    }
    easingsRead.forEach(easing);
    for (const f of frames) f.easing = easing(f.easing);
    computeOffsets(frames);
    return frames;
  };
  const computeOffsets = (all) => {
    const frames = all.filter((f) => !isPlaced(f.offset));
    for (const f of all) f.computed = isPlaced(f.offset) ? null : f.offset;
    const n = frames.length;
    if (!n) return;
    if (frames[n - 1].computed === null) frames[n - 1].computed = 1;
    if (n > 1 && frames[0].computed === null) frames[0].computed = 0;
    for (let i = 1; i < n; i++) {
      if (frames[i].computed !== null) continue;
      let j = i;
      while (frames[j].computed === null) j++;
      const a = frames[i - 1].computed, b = frames[j].computed;
      for (let k = i; k < j; k++) frames[k].computed = a + (b - a) * (k - i + 1) / (j - i + 1);
      i = j;
    }
  };
  // The declared text as CSSOM gives it (what does not parse is dropped).
  const canonical = (name, value) => {
    if (name.startsWith('--')) return value;
    const s = style();
    s.setProperty(name, value);
    const v = s.getPropertyValue(name);
    s.removeProperty(name);
    return v;
  };

  // ------------------------------------------------------------ effects
  const FILLS = ['none', 'forwards', 'backwards', 'both', 'auto'];
  const DIRECTIONS = ['normal', 'reverse', 'alternate', 'alternate-reverse'];
  const readTiming = (t) => {
    const out = {};
    if (t.delay !== undefined) out.delay = double(t.delay);
    if (t.direction !== undefined) out.direction = oneOf(t.direction, DIRECTIONS);
    if (t.duration !== undefined) {
      const d = t.duration;
      if (typeof d === 'object' && d instanceof G.CSSNumericValue) {
        try { out.duration = d.to('ms').value; } catch (e) { fail('The duration is not a time'); }
      } else out.duration = typeof d === 'number' || d === null || typeof d === 'boolean' ? Number(d) : String(d);
    }
    if (t.easing !== undefined) out.easing = String(t.easing);
    if (t.endDelay !== undefined) out.endDelay = double(t.endDelay);
    if (t.fill !== undefined) out.fill = oneOf(t.fill, FILLS);
    if (t.iterationStart !== undefined) out.iterationStart = double(t.iterationStart);
    if (t.iterations !== undefined) out.iterations = Number(t.iterations);
    // "Update the timing properties".
    if (out.iterationStart < 0) fail('iterationStart is negative');
    if (Number.isNaN(out.iterations) || out.iterations < 0) fail('iterations is negative');
    if (typeof out.duration === 'string' ? out.duration !== 'auto' : Number.isNaN(out.duration) || out.duration < 0) {
      fail('Not a duration');
    }
    if (out.easing !== undefined) out.easing = easing(out.easing);
    return out;
  };
  const DEFAULTS = { delay: 0, endDelay: 0, fill: 'auto', iterationStart: 0, iterations: 1, duration: 'auto', direction: 'normal', easing: 'linear' };
  class AnimationEffect {
    constructor(token) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, { timing: Object.assign({}, DEFAULTS), animation: null });
    }
  }
  define(AnimationEffect.prototype, {
    getTiming() { freshEffect(this); return Object.assign({}, of(this).timing); },
    getComputedTiming() {
      freshEffect(this);
      const s = of(this);
      const a = s.animation && of(s.animation);
      const t = scaled(s.timing, a);
      const local = a ? currentTime(a) : null;
      const m = sample(t, local, a ? a.rate : 1, a ? boundary(a) : false);
      const show = (v) => (a ? numberish(a, v) : v);
      return Object.assign({}, s.timing, {
        fill: s.timing.fill === 'auto' ? 'none' : s.timing.fill,
        duration: show(t.duration), delay: s.timing.delay, startTime: show(0),
        endTime: show(t.end), activeDuration: show(t.active), localTime: show(local),
        progress: m.progress, currentIteration: m.iteration,
      });
    },
    updateTiming(timing) {
      const s = of(this);
      const t = readTiming(dictionary(timing));
      detach(this);
      Object.assign(s.timing, t);
      changed(this);
    },
  });
  // The timing in the units of the animation's timeline.
  const scaled = (timing, a) => {
    const { delay, endDelay, iterations } = timing;
    const total = (d, n) => (d === 0 || n === 0 ? 0 : d * n);
    const t = Object.assign({}, timing, { delay, endDelay, duration: timing.duration === 'auto' ? 0 : timing.duration });
    if (a && isProgress(a.timeline)) {
      const whole = rangeLength(a);
      if (timing.duration === 'auto') {
        t.delay = t.endDelay = 0;
        t.duration = Number.isFinite(iterations) && iterations > 0 ? whole / iterations : 0;
      } else {
        const end = delay + total(t.duration, iterations) + endDelay;
        if (t.duration === Infinity && iterations > 0 && Number.isFinite(iterations)) {
          t.delay = t.endDelay = 0;
          t.duration = whole / iterations;
        } else {
          const scale = Number.isFinite(end) && end > 0 ? whole / end : 0;
          t.delay *= scale;
          t.endDelay *= scale;
          t.duration = Number.isFinite(t.duration) ? t.duration * scale : 0;
        }
      }
    }
    t.active = total(t.duration, iterations);
    t.end = Math.max(0, t.delay + t.active + t.endDelay);
    return t;
  };
  // "Calculating the transformed progress" (§4.7 to §4.10).
  const sample = (t, local, rate, atBoundary) => {
    const none = { phase: 'idle', progress: null, iteration: null };
    if (local === null) return none;
    const beforeActive = Math.max(Math.min(t.delay, t.end), 0);
    const activeAfter = Math.max(Math.min(t.delay + t.active, t.end), 0);
    let phase = 'active';
    if (local < beforeActive || rate < 0 && local === beforeActive && !atBoundary) phase = 'before';
    else if (local > activeAfter || rate >= 0 && local === activeAfter && !atBoundary) phase = 'after';
    none.phase = phase;
    const fills = (f) => t.fill === f || t.fill === 'both';
    let time;
    if (phase === 'before') {
      if (!fills('backwards')) return none;
      time = Math.max(local - t.delay, 0);
    } else if (phase === 'active') time = local - t.delay;
    else {
      if (!fills('forwards')) return none;
      time = Math.max(Math.min(local - t.delay, t.active), 0);
    }
    let overall = t.duration === 0 ? (phase === 'before' ? 0 : t.iterations) : time / t.duration;
    overall += t.iterationStart;
    let simple = overall === Infinity ? t.iterationStart % 1 : overall % 1;
    if (simple === 0 && (phase === 'active' || phase === 'after') && time === t.active && t.iterations !== 0) simple = 1;
    let iteration;
    if (phase === 'after' && t.iterations === Infinity) iteration = Infinity;
    else iteration = simple === 1 ? Math.floor(overall) - 1 : Math.floor(overall);
    let forwards = t.direction === 'normal';
    if (t.direction.startsWith('alternate')) {
      const d = t.direction === 'alternate' ? iteration : iteration + 1;
      forwards = d === Infinity || d % 2 === 0;
    }
    const directed = forwards ? simple : 1 - simple;
    const before = forwards && phase === 'before' || !forwards && phase === 'after';
    const progress = t.easing === 'linear' ? directed : N.easing(t.easing, directed, before);
    return { phase, progress, iteration };
  };
  const PSEUDO = /^::?(before|after|first-line|first-letter)$|^::(marker|placeholder|selection|backdrop|file-selector-button|checkmark|picker-icon|details-content|target-text|search-text|spelling-error|grammar-error)$|^::(part|highlight|view-transition-(group|image-pair|old|new))\([\w -]+\)$/i;
  const pseudo = (v) => {
    if (v === null || v === undefined) return null;
    v = String(v);
    if (!PSEUDO.test(v)) throw new DOMException(`Not a pseudo-element: ${v}`, 'SyntaxError');
    return `::${v.replace(/^:+/, '').replace(/^[^(]+/, (n) => n.toLowerCase())}`;
  };
  class KeyframeEffect extends AnimationEffect {
    constructor(target, keyframes, options) {
      if (arguments.length === 1 && target instanceof KeyframeEffect) {
        freshEffect(target);
        super(MAKE);
        const { timing, frames, composite, iterationComposite, pseudo: p, target: t } = of(target);
        Object.assign(of(this), {
          timing: Object.assign({}, timing), composite, iterationComposite, pseudo: p, target: t,
          frames: frames.map((f) => Object.assign({}, f, { props: new Map(f.props) })),
        });
        return;
      }
      need(arguments.length, 2, "Failed to construct 'KeyframeEffect'");
      if (target !== null && target !== undefined && !isElement(target)) fail('The target is not an element');
      const o = typeof options === 'number' ? { duration: options } : dictionary(options);
      const timing = readTiming(o);
      const composite = o.composite === undefined ? 'replace' : oneOf(o.composite, COMPOSITE.slice(0, 3));
      const iterationComposite = o.iterationComposite === undefined ? 'replace' : oneOf(o.iterationComposite, ['replace', 'accumulate']);
      const p = pseudo(o.pseudoElement);
      const frames = processKeyframes(keyframes);
      super(MAKE);
      const s = of(this);
      Object.assign(s.timing, timing);
      Object.assign(s, { target: target || null, pseudo: p, frames, composite, iterationComposite });
    }
  }
  define(KeyframeEffect.prototype, {
    get target() { return of(this).target; },
    set target(v) {
      const s = of(this);
      if (v !== null && v !== undefined && !isElement(v)) fail('The target is not an element');
      detach(this);
      s.target = v || null;
      s.sent = false;
      changed(this);
    },
    get pseudoElement() { return of(this).pseudo; },
    set pseudoElement(v) {
      const s = of(this);
      v = pseudo(v);
      detach(this);
      s.pseudo = v;
      s.sent = false;
      changed(this);
    },
    get composite() { return of(this).composite; },
    set composite(v) {
      if (COMPOSITE.slice(0, 3).includes(String(v))) of(this).composite = String(v);
    },
    get iterationComposite() { return of(this).iterationComposite; },
    set iterationComposite(v) {
      if (v === 'replace' || v === 'accumulate') of(this).iterationComposite = v;
    },
    getKeyframes() {
      const s = of(this);
      return framesOf(this).map((f) => {
        const placed = isPlaced(f.offset);
        const out = {
          offset: placed ? { rangeName: f.offset.name, offset: f.offset.offset } : f.offset,
          computedOffset: placed ? placedOffset(s, f) : f.computed, easing: f.easing, composite: f.composite,
        };
        for (const [k, v] of f.props) {
          const text = f.computedValues ? v : canonical(k, v);
          if (text !== '') out[idlName(k)] = text;
        }
        return out;
      });
    },
    setKeyframes(keyframes) {
      const s = of(this);
      need(arguments.length, 1, "Failed to execute 'setKeyframes' on 'KeyframeEffect'");
      const frames = processKeyframes(keyframes);
      detach(this);
      s.frames = frames;
      s.sent = false;
      changed(this);
    },
  });
  // The keyframes; those of a CSS animation come from the engine.
  const framesOf = (effect) => {
    const s = of(effect);
    if (s.frames) return s.frames;
    const list = N.cssKeyframes(s.css).map((f) => {
      const props = new Map();
      for (let i = 2; i < f.length; i += 2) props.set(f[i], f[i + 1]);
      return { offset: keyframeOffset(f[0]), easing: f[1], composite: 'auto', props, computedValues: true };
    });
    computeOffsets(list);
    return list;
  };
  // Where a keyframe in a named range is along the attachment range.
  const placedOffset = (s, f) => {
    const a = s.animation && of(s.animation);
    if (!a || !(a.timeline instanceof ViewTimeline)) return null;
    const at = place(a.timeline, a.range[0], a.range[1]);
    if (!at || at[3] === at[4]) return null;
    const k = place(a.timeline, `${f.offset.name} ${f.offset.offset}`, 'normal');
    return (k[3] - at[3]) / (at[4] - at[3]);
  };
  const changed = (effect) => {
    const { animation } = of(effect);
    if (!animation) return;
    const a = of(animation);
    updateFinished(a, false, false);
    push(a);
  };

  // ------------------------------------------------------------ animations
  let nextUid = 1;
  let nextSerial = 1;
  // Those with an effect to show or to end (kept alive by it).
  const live = new Set();
  const newPromise = (s, which, resolved) => {
    const p = { settled: !!resolved };
    if (resolved) p.promise = Promise.resolve(s.self);
    else {
      p.promise = new Promise((res, rej) => {
        p.resolve = () => { p.settled = true; res(s.self); };
        p.reject = (e) => { p.settled = true; p.promise.catch(() => {}); rej(e); };
      });
    }
    s[which] = p;
  };
  class Animation extends EventTarget {
    constructor(effect, timeline, token, state) {
      if (token !== MAKE) {
        if (effect !== undefined && effect !== null && !(effect instanceof AnimationEffect)) fail('Not an AnimationEffect');
        if (timeline !== undefined && timeline !== null && !(timeline instanceof AnimationTimeline)) fail('Not an AnimationTimeline');
      }
      super();
      const s = {
        self: this, uid: nextUid++, serial: nextSerial++, id: '', effect: null,
        timeline: timeline === undefined ? documentTimeline : timeline,
        start: null, hold: null, rate: 1, pendingRate: null, pending: null, align: false,
        previous: null, replace: 'active', timer: 0, range: ['normal', 'normal'], css: 0, handlers: {},
      };
      hidden.set(this, s);
      Object.assign(s, state);
      newPromise(s, 'ready', true);
      newPromise(s, 'finished', false);
      if (effect) {
        const old = of(effect).animation;
        if (old) old.effect = null;
        s.effect = effect;
        of(effect).animation = this;
        of(effect).sent = false;
      }
    }
  }
  const timelineTime = (s) => {
    const t = s.timeline;
    if (!t) return null;
    if (!isProgress(t)) return now() - of(t).origin;
    const p = place(t, s.range[0], s.range[1]);
    return p ? part(p) : null;
  };
  // The attachment range, in hundredths of the timeline.
  const spanOf = (s) => {
    const p = place(s.timeline, s.range[0], s.range[1]);
    if (!p) return [0, 100];
    const at = (v) => (v - p[1]) / (p[2] - p[1]) * 100;
    return [at(p[3]), at(p[4])];
  };
  const rangeLength = (s) => { const [a, b] = spanOf(s); return b - a; };
  const boundary = (s) => {
    if (!isProgress(s.timeline)) return false;
    const p = place(s.timeline, s.range[0], s.range[1]);
    return !!(p && p[5]);
  };
  const numberish = (s, v) => (v === null || !isProgress(s.timeline) ? v : percent(v));
  const endOf = (s) => (s.effect ? scaled(of(s.effect).timing, s).end : 0);
  // Its start along a progress timeline follows the range until set.
  const startOf = (s) => {
    if (!s.align || s.start === null || !isProgress(s.timeline)) return s.start;
    const span = spanOf(s);
    return s.start = s.rate >= 0 ? span[0] : span[1];
  };
  const running = (s) => {
    const t = timelineTime(s), start = startOf(s);
    if (t === null || start === null) return null;
    // (Without the noise of the clock's sums.)
    return Math.round((t - start) * s.rate * 1e6) / 1e6 + 0;
  };
  const currentTime = (s) => (s.hold !== null ? s.hold : running(s));
  const effectiveRate = (s) => (s.pendingRate !== null ? s.pendingRate : s.rate);
  const applyRate = (s) => {
    if (s.pendingRate !== null) s.rate = s.pendingRate;
    s.pendingRate = null;
  };
  const playState = (s) => {
    const t = currentTime(s);
    if (t === null && s.start === null && !s.pending) return 'idle';
    if (s.pending === 'pause' || s.start === null && s.pending !== 'play') return 'paused';
    const rate = effectiveRate(s);
    if (t !== null && (rate > 0 && t >= endOf(s) || rate < 0 && t <= 0)) return 'finished';
    return 'running';
  };
  const schedule = (s, what) => {
    s.pending = what;
    waiting.add(s);
    wake();
  };
  const unschedule = (s) => {
    s.pending = null;
    waiting.delete(s);
  };
  // "Pending play task" and "pending pause task".
  const runPending = (s) => {
    if (!s.pending) return;
    const ready = timelineTime(s);
    if (ready === null) {
      // It waits for its timeline.
      if (s.timeline) { waiting.add(s); idleWait(); }
      return;
    }
    if (s.pending === 'play') {
      if (s.align && isProgress(s.timeline)) {
        applyRate(s);
        s.start = 0;
        s.hold = null;
        startOf(s);
      } else if (s.hold !== null) {
        applyRate(s);
        if (s.rate === 0) s.start = ready;
        else {
          s.start = ready - s.hold / s.rate;
          s.hold = null;
        }
      } else if (s.start !== null && s.pendingRate !== null) {
        const t = (ready - s.start) * s.rate;
        applyRate(s);
        if (s.rate === 0) { s.hold = t; s.start = ready; } else s.start = ready - t / s.rate;
      }
    } else {
      if (s.start !== null && s.hold === null) s.hold = (ready - startOf(s)) * s.rate;
      applyRate(s);
      s.start = null;
    }
    s.pending = null;
    s.ready.resolve();
    updateFinished(s, false, false);
    push(s);
  };
  let idling = 0;
  const idleWait = () => {
    if (idling) return;
    idling = setTimeout(() => { idling = 0; if (waiting.size) wake(); }, 100);
  };
  const play = (s, rewind) => {
    const aborted = s.pending === 'pause';
    let hasReady = false;
    const finite = isProgress(s.timeline);
    const t = currentTime(s);
    const rate = effectiveRate(s);
    const end = endOf(s);
    let seek = null;
    if (finite) {
      if (rewind || t === null) { s.align = true; if (s.start === null && s.hold === null) s.hold = null; }
    } else if (rate >= 0 && (t === null || rewind && (t < 0 || t >= end)) && (rate > 0 || t === null)) seek = 0;
    else if (rate < 0 && (t === null || rewind && (t <= 0 || t > end))) {
      if (end === Infinity) invalidState('The animation has no end to play from');
      seek = end;
    }
    if (seek !== null) s.hold = seek;
    if (s.hold !== null) s.start = null;
    if (finite && s.align) s.start = null;
    if (s.pending) {
      unschedule(s);
      hasReady = true;
    }
    if (s.hold === null && seek === null && !aborted && s.pendingRate === null && !(finite && s.align)) return;
    if (!hasReady) newPromise(s, 'ready', false);
    schedule(s, 'play');
    updateFinished(s, false, false);
    push(s);
  };
  const pause = (s) => {
    if (s.pending === 'pause' || playState(s) === 'paused') return;
    let seek = null, hasReady = false;
    if (currentTime(s) === null) {
      if (isProgress(s.timeline)) s.align = true;
      if (effectiveRate(s) >= 0) seek = 0;
      else {
        seek = endOf(s);
        if (seek === Infinity) invalidState('The animation has no end to pause at');
      }
    }
    if (seek !== null) s.hold = seek;
    if (s.pending === 'play') {
      unschedule(s);
      hasReady = true;
    }
    if (!hasReady) newPromise(s, 'ready', false);
    schedule(s, 'pause');
    updateFinished(s, false, false);
    push(s);
  };
  // "Update an animation's finished state".
  const updateFinished = (s, seeked, sync) => {
    const t = seeked ? currentTime(s) : running(s);
    if (t !== null && s.start !== null && !s.pending) {
      const end = endOf(s);
      if (s.rate > 0 && t >= end) s.hold = seeked ? t : s.previous === null ? end : Math.max(s.previous, end);
      else if (s.rate < 0 && t <= 0) s.hold = seeked ? t : s.previous === null ? 0 : Math.min(s.previous, 0);
      else if (s.rate !== 0) {
        if (seeked && s.hold !== null) s.start = timelineTime(s) - s.hold / s.rate;
        s.hold = null;
      }
    }
    s.previous = currentTime(s);
    const done = playState(s) === 'finished';
    if (done && !s.finished.settled) {
      if (sync) finished(s);
      else if (!s.ending) {
        s.ending = true;
        microtask(() => {
          if (!s.ending) return;
          s.ending = false;
          if (playState(s) !== 'finished') return;
          removeReplaced(s);
          finished(s);
        });
      }
    } else if (!done) {
      s.ending = false;
      if (s.finished.settled) newPromise(s, 'finished', false);
    }
    watch(s);
  };
  const finished = (s) => {
    s.ending = false;
    if (s.finished.settled) return;
    // (One that a script finished: when the frame is updated.)
    if (s.replace === 'active') requestAnimationFrame(() => { if (playState(s) === 'finished') removeReplaced(s); });
    s.finished.resolve();
    const end = s.rate < 0 ? 0 : endOf(s);
    const at = s.start === null || s.rate === 0 ? undefined : s.start + end / s.rate;
    announce(s.self, 'finish', currentTime(s), at);
  };
  // Comes back when it ends: a timer, or the next scrolling.
  const watch = (s) => {
    clearTimeout(s.timer);
    s.timer = 0;
    const state = playState(s);
    if (state === 'idle' || !s.effect) live.delete(s); else live.add(s);
    if (state === 'finished' && s.finished.settled && !inEffect(s)) live.delete(s);
    if (isProgress(s.timeline)) { followScrolling(); return; }
    if (state !== 'running' || s.pending || !s.rate) return;
    const left = (s.rate > 0 ? endOf(s) - currentTime(s) : currentTime(s)) / Math.abs(s.rate);
    if (left < 2147483647) s.timer = setTimeout(ended, Math.max(0, left), s);
  };
  const ended = (s) => {
    thaw();
    if (s.css && !fresh(s)) return;
    updateFinished(s, false, false);
    if (s.hold !== null) push(s);
  };
  let following = false;
  const followScrolling = () => {
    if (following) return;
    following = true;
    G.document.addEventListener('scroll', () => {
      thaw();
      for (const s of live) {
        if (!isProgress(s.timeline) || s.css && !fresh(s)) continue;
        const { hold } = s;
        updateFinished(s, false, false);
        if (hold !== s.hold) push(s);
      }
    }, { capture: true, passive: true });
  };
  const sampleOf = (s) => (s.effect
    ? sample(scaled(of(s.effect).timing, s), currentTime(s), s.rate, boundary(s)) : { phase: 'idle', progress: null });
  const inEffect = (s) => sampleOf(s).progress !== null;
  // "Current or in effect" (§4.8.1): what getAnimations() lists.
  const relevant = (s) => {
    if (!s.effect || s.replace === 'removed') return false;
    const state = playState(s);
    if (state === 'idle') return false;
    const m = sampleOf(s);
    if (m.progress !== null) return true;
    if (state === 'finished') return false;
    if (m.phase === 'active' || isProgress(s.timeline)) return true;
    const rate = effectiveRate(s);
    return m.phase === 'before' && rate > 0 || m.phase === 'after' && rate < 0;
  };
  // Hands its state to the engine.
  const push = (s) => {
    if (s.css) {
      const gone = playState(s) === 'idle';
      const start = s.align || s.start === null ? null : isProgress(s.timeline) ? s.start : toClock(s.start);
      N.controlCss(s.css, start, s.hold, s.rate, gone ? 1 : 0, toClock(now()));
      s.adopted = true;
      return;
    }
    const e = s.effect && of(s.effect);
    const t = e && e.target;
    const shown = t && s.timeline && s.replace !== 'removed' && playState(s) !== 'idle'
      && (s.start !== null || s.hold !== null || s.align);
    if (!shown || playState(s) === 'finished' && !inEffect(s)) {
      if (s.shown) N.removeAnimation(s.uid);
      s.shown = false;
      if (e) e.sent = false;
      return;
    }
    const { timing } = e;
    let frames;
    if (!e.sent) {
      frames = framesOf(s.effect).map((f) => [
        isPlaced(f.offset) ? `${f.offset.name} ${f.offset.offset}` : f.computed, f.easing,
        declarations(f.props),
      ]);
      // (Values of the parent are read anew each time.)
      e.sent = !frames.some((f) => /\b(inherit|unset|revert|currentcolor)\b/i.test(f[2]));
    }
    const progress = isProgress(s.timeline);
    let on;
    if (progress) {
      const l = of(s.timeline);
      const node = !l.subject && l.source === documentScroller() ? G.document.documentElement : l.subject || l.source;
      on = [l.subject ? [node, l.axis, l.inset] : [node, l.axis], s.range[0], s.range[1],
        timing.duration === 'auto' || timing.duration === Infinity];
    }
    N.setAnimation(s.uid, t, e.pseudo || '', frames,
      [timing.delay, timing.endDelay, timing.duration === 'auto' ? 0 : timing.duration, timing.iterations,
        timing.iterationStart, timing.direction, timing.fill === 'auto' ? 'none' : timing.fill, timing.easing],
      s.start === null || progress && s.align ? null : progress ? s.start : toClock(s.start + of(s.timeline).origin),
      s.hold, s.rate, toClock(now()), on);
    s.shown = true;
  };
  // "Set the current time" without the finished state.
  const seekTo = (s, t) => {
    const at = timelineTime(s);
    s.align = false;
    if (s.hold !== null || s.start === null || at === null || s.rate === 0) s.hold = t;
    else s.start = at - t / s.rate;
    if (at === null) s.start = null;
    s.previous = null;
  };
  // A time given by a script, in the units of the timeline.
  const timeFrom = (s, v) => {
    if (v === null || v === undefined) return null;
    const css = typeof v === 'object' && v instanceof G.CSSNumericValue;
    if (isProgress(s.timeline)) {
      if (!css) fail('A time along a scroll timeline is a percentage');
      try { return v.to('percent').value; } catch (e) { return fail('A time along a scroll timeline is a percentage'); }
    }
    if (!css) return double(v);
    if (v instanceof G.CSSUnitValue && v.unit === 'number') return v.value;
    try { return v.to('ms').value; } catch (e) { return fail('Not a time'); }
  };
  // A bound of the attachment range as CSS text.
  const rangeBound = (v) => {
    if (typeof v === 'object' && v !== null) {
      if (v instanceof G.CSSKeywordValue) v = v.value;
      else {
        const num = v instanceof G.CSSNumericValue ? v : v.offset;
        const name = v instanceof G.CSSNumericValue || v.rangeName === undefined || v.rangeName === null ? '' : `${oneOf(v.rangeName, RANGES)} `;
        if (num !== undefined && !(num instanceof G.CSSNumericValue)) fail('Not a CSSNumericValue');
        if (num === undefined && !name) fail('Not a range');
        v = `${name}${num === undefined ? '' : num}`;
      }
    }
    const text = String(v).trim();
    if (text === 'normal') return text;
    const m = /^(?:([a-z-]+)(?:\s+|$))?(.*)$/i.exec(text);
    const name = m && m[1] ? m[1].toLowerCase() : '';
    if (!m || name && !RANGES.includes(name) || !name && !m[2]) fail(`Not a range: ${text}`);
    if (m[2]) {
      const n = numeric(m[2]);
      if (!n || RELATIVE.test(m[2])) fail(`Not a range: ${text}`);
      const t = n.type();
      if (t.length !== 1 && t.percent !== 1) fail(`Not a range: ${text}`);
      return `${name}${name ? ' ' : ''}${n}`;
    }
    return name;
  };
  const RELATIVE = /\d(em|rem|ex|rex|ch|rch|cap|rcap|ic|ric|lh|rlh|[sld]?v(w|h|i|b|min|max)|cq(w|h|i|b|min|max))\b/i;
  const showBound = (text, end) => {
    if (text === 'normal') return text;
    const m = /^([a-z][a-z-]*(?![\w(-]))?\s*(.*)$/i.exec(text);
    return { rangeName: m[1] || null, offset: m[2] ? numeric(m[2]) : percent(end ? 100 : 0) };
  };
  const handler = (name) => ({
    get [`on${name}`]() { const h = of(this).handlers[name]; return h ? h.f : null; },
    set [`on${name}`](f) {
      const s = of(this);
      const h = s.handlers[name];
      if (typeof f !== 'function' && (typeof f !== 'object' || f === null)) {
        if (h) { this.removeEventListener(name, h.call); delete s.handlers[name]; }
      } else if (h) h.f = f;
      else {
        const made = s.handlers[name] = { f, call: (e) => (typeof made.f === 'function' ? made.f.call(this, e) : undefined) };
        this.addEventListener(name, made.call);
      }
    },
  });
  // The state behind an animation, up to date with the engine's.
  const up = (o) => {
    const s = of(o);
    if (s.css) fresh(s);
    return s;
  };
  // What a script does that changes whether it is paused is final.
  const own = (s, change) => {
    const paused = playState(s) === 'paused';
    change();
    if (s.css && paused !== (playState(s) === 'paused')) s.own = true;
  };
  define(Animation.prototype, {
    get id() { return of(this).id; },
    set id(v) { of(this).id = String(v); },
    get effect() { return of(this).effect; },
    set effect(v) {
      if (v !== null && v !== undefined && !(v instanceof AnimationEffect)) fail('Not an AnimationEffect');
      const s = up(this);
      v = v || null;
      if (v === s.effect) return;
      if (s.css) takeOver(s);
      if (s.pending) waiting.add(s);
      if (s.effect) of(s.effect).animation = null;
      if (v && of(v).animation) of(v).animation.effect = null;
      s.effect = v;
      if (v) {
        of(v).animation = this;
        of(v).sent = false;
      }
      updateFinished(s, false, false);
      push(s);
    },
    get timeline() { return up(this).timeline; },
    set timeline(v) {
      if (v !== null && v !== undefined && !(v instanceof AnimationTimeline)) fail('Not an AnimationTimeline');
      const s = up(this);
      v = v || null;
      if (v === s.timeline) return;
      if (s.css) takeOver(s);
      const state = playState(s);
      const t = currentTime(s);
      const end = endOf(s);
      const progress = t === null ? null : end === 0 || !Number.isFinite(end) ? 0 : t / end;
      const from = isProgress(s.timeline), to = isProgress(v);
      s.timeline = v;
      if (to) {
        s.align = true;
        s.start = s.hold = null;
        if (state === 'running' || state === 'finished') {
          if (!s.pending) newPromise(s, 'ready', false);
          schedule(s, 'play');
        } else if (state === 'paused' && progress !== null) s.hold = progress * endOf(s);
      } else if (from && progress !== null) {
        s.align = false;
        const at = progress * endOf(s);
        s.start = s.hold = null;
        if (state === 'paused' || timelineTime(s) === null) s.hold = at;
        else s.start = timelineTime(s) - (s.rate ? at / s.rate : 0);
      }
      if (s.start !== null) s.hold = null;
      updateFinished(s, false, false);
      push(s);
    },
    get startTime() { const s = up(this); return numberish(s, startOf(s)); },
    set startTime(v) {
      const s = up(this);
      v = timeFrom(s, v);
      const at = timelineTime(s);
      s.align = false;
      if (at === null && v !== null) s.hold = null;
      const previous = currentTime(s);
      own(s, () => {
        applyRate(s);
        s.start = v;
        if (v !== null) { if (s.rate !== 0) s.hold = null; } else s.hold = previous;
        if (s.pending) {
          unschedule(s);
          s.ready.resolve();
        }
      });
      updateFinished(s, true, false);
      push(s);
    },
    get currentTime() { const s = up(this); return numberish(s, currentTime(s)); },
    set currentTime(v) {
      const s = up(this);
      v = timeFrom(s, v);
      if (v === null) {
        if (currentTime(s) !== null) fail('The current time cannot be unset');
        return;
      }
      seekTo(s, v);
      if (s.pending === 'pause') {
        s.hold = v;
        applyRate(s);
        s.start = null;
        unschedule(s);
        s.ready.resolve();
      }
      updateFinished(s, true, false);
      push(s);
    },
    get overallProgress() {
      const s = up(this);
      const t = currentTime(s);
      if (!s.effect || t === null) return null;
      const end = endOf(s);
      if (end === 0) return t < 0 ? 0 : 1;
      if (end === Infinity) return 0;
      return Math.min(1, Math.max(0, t / end));
    },
    get playbackRate() { return up(this).rate; },
    set playbackRate(v) {
      const s = up(this);
      v = double(v);
      s.pendingRate = null;
      const t = currentTime(s);
      const flipped = s.rate < 0 !== v < 0;
      s.rate = v;
      if (!isProgress(s.timeline)) {
        if (t !== null) {
          seekTo(s, t);
          if (s.pending === 'pause') s.hold = t;
          updateFinished(s, true, false);
        }
      } else if (s.start !== null && flipped && !s.align) s.start = endOf(s) - s.start;
      updateFinished(s, false, false);
      push(s);
    },
    get playState() { return playState(up(this)); },
    get replaceState() { return of(this).replace; },
    get pending() { return !!up(this).pending; },
    get ready() { return up(this).ready.promise; },
    get finished() {
      const s = up(this);
      return s.finished.promise;
    },
    cancel() {
      const s = up(this);
      if (playState(s) !== 'idle') {
        if (s.pending) {
          unschedule(s);
          applyRate(s);
          s.ready.reject(new DOMException('The animation was cancelled', 'AbortError'));
          newPromise(s, 'ready', true);
        }
        if (!s.finished.settled) s.finished.reject(new DOMException('The animation was cancelled', 'AbortError'));
        newPromise(s, 'finished', false);
        s.ending = false;
        announce(this, 'cancel', null);
      }
      s.hold = s.start = s.previous = null;
      s.align = false;
      clearTimeout(s.timer);
      live.delete(s);
      push(s);
    },
    finish() {
      const s = up(this);
      const rate = effectiveRate(s);
      const end = endOf(s);
      if (rate === 0 || rate > 0 && end === Infinity) invalidState('The animation has no end');
      if (playState(s) === 'paused') s.own = true;
      applyRate(s);
      const limit = rate > 0 ? end : 0;
      seekTo(s, limit);
      const at = timelineTime(s);
      if (s.start === null && at !== null) s.start = at - limit / s.rate;
      if (s.pending && s.start !== null) {
        if (s.pending === 'pause') s.hold = null;
        unschedule(s);
        s.ready.resolve();
      }
      updateFinished(s, true, true);
      push(s);
    },
    play() { const s = up(this); play(s, true); s.own = true; },
    pause() { const s = up(this); pause(s); s.own = true; },
    updatePlaybackRate(rate) {
      const s = up(this);
      need(arguments.length, 1, "Failed to execute 'updatePlaybackRate' on 'Animation'");
      rate = double(rate);
      const state = playState(s);
      s.pendingRate = rate;
      if (s.pending) return;
      if (state === 'idle' || state === 'paused') applyRate(s);
      else if (state === 'finished') {
        const t = running(s);
        const at = timelineTime(s);
        s.start = rate === 0 ? at : at === null || t === null ? null : at - t / rate;
        applyRate(s);
        updateFinished(s, false, false);
      } else {
        play(s, false);
        return;
      }
      push(s);
    },
    reverse() {
      const s = up(this);
      if (timelineTime(s) === null) invalidState('The animation has no active timeline');
      const old = s.pendingRate;
      s.pendingRate = 0 - effectiveRate(s);
      try { own(s, () => play(s, true)); } catch (e) {
        s.pendingRate = old;
        throw e;
      }
    },
    persist() { const s = of(this); if (s.replace !== 'persisted') { live.add(s); s.replace = 'persisted'; push(s); } },
    commitStyles() {
      const s = up(this);
      const e = s.effect && of(s.effect);
      const t = e && e.target;
      const no = (what, name) => { throw new DOMException(what, name); };
      if (!t) return;
      if (e.pseudo || !t.style) no('The target has no style attribute', 'NoModificationAllowedError');
      const cs = G.getComputedStyle(t);
      if (!t.isConnected || !t.checkVisibility({})) no('The target is not rendered', 'InvalidStateError');
      // (Also when it does not fill, or was replaced.)
      const { replace } = s;
      const { fill } = e.timing;
      const alter = !s.css && (replace === 'removed' || !inEffect(s));
      // Without those above it.
      const above = Array.from(live).filter((o) => o !== s && !o.css && o.shown && o.effect
        && of(o.effect).target === t && of(o.effect).pseudo === null && o.serial > s.serial)
        .sort((a, b) => a.serial - b.serial);
      for (const o of above) {
        N.removeAnimation(o.uid);
        o.shown = of(o.effect).sent = false;
      }
      if (alter) { s.replace = 'persisted'; e.timing.fill = 'both'; push(s); }
      const list = longhands(s.effect);
      // (Custom properties are not in the engine's animations; numbers of
      // `line-height` stay relative.)
      const given = (n) => {
        const m = sampleOf(s);
        const at = m.progress === null ? (m.phase === 'before' ? 0 : 1) : m.progress;
        let v = '';
        for (const f of framesOf(s.effect)) if (f.props.has(n) && (v === '' || f.computed <= at)) v = f.props.get(n);
        return v;
      };
      const values = list.map((n) => {
        const own = n.startsWith('--') || n === 'line-height' ? given(n) : '';
        return [n, n.startsWith('--') || /^[\d.]+$/.test(own) ? own : cs.getPropertyValue(n)];
      });
      if (alter) { s.replace = replace; e.timing.fill = fill; push(s); }
      above.forEach(push);
      for (const [n, v] of values) if (v !== '') t.style.setProperty(n, v);
    },
    get rangeStart() { return showBound(up(this).range[0], false); },
    set rangeStart(v) { setRange(this, 0, v); },
    get rangeEnd() { return showBound(up(this).range[1], true); },
    set rangeEnd(v) { setRange(this, 1, v); },
  });
  for (const n of ['finish', 'cancel', 'remove']) define(Animation.prototype, handler(n));
  const setRange = (o, i, v) => {
    const s = up(o);
    v = rangeBound(v);
    if (s.css) takeOver(s);
    s.range = i ? [s.range[0], v] : [v, s.range[1]];
    updateFinished(s, false, false);
    push(s);
  };

  // The longhands that the keyframes of an effect set.
  const longhands = (effect) => {
    const names = new Set();
    for (const f of framesOf(effect)) for (const n of f.props.keys()) names.add(n);
    const out = new Set();
    for (const n of names) {
      if (n.startsWith('--')) { out.add(n); continue; }
      const st = style();
      st.cssText = '';
      st.setProperty(n, 'initial');
      for (const l of Array.from(st)) out.add(l);
      st.cssText = '';
    }
    return Array.from(out);
  };

  // Finished animations that later ones cover are removed (§5.5).
  // One that finishes may cover those before it on its target.
  const removeReplaced = (by) => {
    const target = by.effect && of(by.effect).target;
    if (!target) return;
    const covered = new Map(); // of each target: the properties
    const list = Array.from(live).filter((s) => !s.css && s.effect && of(s.effect).target === target && s.replace === 'active');
    list.sort((a, b) => b.serial - a.serial);
    for (const s of list) {
      if (s.pending || isProgress(s.timeline) || playState(s) !== 'finished' || !inEffect(s)) continue;
      const e = of(s.effect);
      let at = covered.get(e.target);
      if (!at) covered.set(e.target, at = new Map());
      let names = at.get(e.pseudo);
      if (!names) at.set(e.pseudo, names = new Set());
      const own = new Set();
      for (const n of longhands(s.effect)) own.add(n);
      if (own.size && Array.from(own).every((n) => names.has(n))) {
        s.replace = 'removed';
        push(s);
        live.delete(s);
        announce(s.self, 'remove', currentTime(s));
      }
      for (const n of own) names.add(n);
    }
  };

  // ------------------------------------------------------------ CSS
  class CSSAnimation extends Animation {
    constructor(token, effect, timeline, state) {
      if (token !== MAKE) fail('Illegal constructor');
      super(effect, timeline, MAKE, state);
    }
  }
  class CSSTransition extends Animation {
    constructor(token, effect, timeline, state) {
      if (token !== MAKE) fail('Illegal constructor');
      super(effect, timeline, MAKE, state);
    }
  }
  define(CSSAnimation.prototype, { get animationName() { return of(this).name; } });
  define(CSSTransition.prototype, { get transitionProperty() { return of(this).name; } });
  const styled = new Map(); // by the engine's identity
  // Reads its times from the engine, until a script plays it. False once
  // the engine has it no more.
  const fresh = (s) => {
    if (!s.css) return true;
    const t = N.cssAnimationTimes(s.css);
    if (t && s.adopted) {
      // A script plays it, which its play state still can stop unless a
      // script did that too (CSS Animations 2 §4).
      if (t[2] !== s.paused) {
        s.paused = t[2];
        if (!s.own && t[2] !== (playState(s) === 'paused')) (t[2] ? pause : play)(s, false);
      }
      return true;
    }
    if (t) {
      s.paused = t[2];
      s.align = isProgress(s.timeline);
      s.start = s.align ? (t[1] === null ? 0 : null) : t[0] === null ? null : t[0] - N.clockOrigin();
      s.hold = t[1] === null ? null : s.align ? t[1] * rangeLength(s) / 100 : t[1];
      startOf(s);
      if (t[1] === null) {
        // (Past its end, it holds.)
        updateFinished(s, false, false);
      }
      return true;
    }
    s.adopted = true;
    styled.delete(s.css);
    if (playState(s) === 'idle') {
      s.css = 0;
      return false;
    }
    const over = s.start !== null && s.self instanceof CSSTransition && running(s) >= endOf(s);
    if (over) s.hold = endOf(s);
    else {
      s.start = s.hold = null;
      if (!s.finished.settled) s.finished.reject(new DOMException('The animation was cancelled', 'AbortError'));
      newPromise(s, 'finished', false);
      announce(s.self, 'cancel', null);
    }
    s.css = 0;
    s.shown = false;
    if (over) updateFinished(s, false, false);
    return false;
  };
  const freshEffect = (effect) => {
    const { animation } = of(effect);
    if (animation) up(animation);
  };
  // A script changed its effect: it runs as one of the script's.
  const takeOver = (s) => {
    if (!s.css) return;
    if (!s.adopted) fresh(s);
    if (!s.css) return;
    const e = of(s.effect);
    e.frames = framesOf(s.effect);
    e.css = 0;
    e.sent = false;
    N.controlCss(s.css, null, null, 1, 2, toClock(now()));
    styled.delete(s.css);
    s.css = 0;
    s.adopted = true;
  };
  const detach = (effect) => {
    const { animation } = of(effect);
    if (animation) takeOver(of(animation));
  };
  const timelineOf = (t) => {
    if (t === true) return documentTimeline;
    if (t === null) return null;
    for (const s of styled.values()) {
      const l = s.timeline;
      if (!isProgress(l) || of(l).key === undefined) continue;
      const k = of(l).key;
      if (k.length === t.length && k.every((v, i) => v === t[i])) return l;
    }
    return t.length === 3 ? new ViewTimeline(null, MAKE, { subject: t[0], axis: t[1], inset: t[2], key: t })
      : new ScrollTimeline(null, MAKE, { source: t[0] || documentScroller(), axis: t[1], key: t });
  };
  const readStyled = () => {
    const seen = new Set();
    const out = [];
    for (const [uid, target, pseudoElement, transition, name, , , t, line, from, to] of N.cssAnimations()) {
      seen.add(uid);
      let s = styled.get(uid);
      if (!s) {
        const effect = new KeyframeEffect(target, null, {});
        const e = of(effect);
        e.css = uid;
        e.frames = null;
        e.pseudo = pseudoElement || null;
        const C = transition ? CSSTransition : CSSAnimation;
        s = of(new C(MAKE, effect, timelineOf(line), { css: uid, name, range: [from, to] }));
        s.serial = 0;
        styled.set(uid, s);
      }
      if (!s.adopted) {
        Object.assign(of(s.effect).timing, {
          delay: t[0], endDelay: t[1], duration: t[7] ? 'auto' : t[2], iterations: t[3], direction: t[4], fill: t[5], easing: t[6],
        });
        s.range = [from, to];
        if (s.key !== undefined && line && line !== true && JSON.stringify(line.slice(1)) !== s.key) s.timeline = timelineOf(line);
        s.key = line && line !== true ? JSON.stringify(line.slice(1)) : undefined;
      }
      out.push(s);
    }
    for (const [uid, s] of styled) if (!seen.has(uid)) fresh(s);
    return out;
  };
  // All relevant animations whose target `of` takes, in composite order.
  const listAll = (wanted) => {
    const css = readStyled().filter((s) => { fresh(s); return relevant(s); });
    const own = Array.from(live).filter((s) => !s.css && relevant(s)).sort((a, b) => a.serial - b.serial);
    const at = (a, b) => {
      const [x, y] = [of(a.effect), of(b.effect)];
      if (x.target !== y.target) return x.target.compareDocumentPosition(y.target) & 4 ? -1 : 1;
      const rank = (p) => (p === null ? 0 : p === '::before' ? 1 : 2);
      return rank(x.pseudo) - rank(y.pseudo);
    };
    const transitions = css.filter((s) => s.self instanceof CSSTransition)
      .sort((a, b) => at(a, b) || (a.name < b.name ? -1 : 1));
    const animations = css.filter((s) => s.self instanceof CSSAnimation);
    animations.sort(at);
    return [...transitions, ...animations, ...own].filter((s) => {
      const e = of(s.effect);
      return e.target && wanted(e.target, e.pseudo);
    }).map((s) => s.self);
  };

  // ------------------------------------------------------------ elements
  class AnimationPlaybackEvent extends Event {
    constructor(type, init) {
      need(arguments.length, 1, "Failed to construct 'AnimationPlaybackEvent'");
      init = dictionary(init);
      super(type, init);
      const time = (v) => (v === undefined || v === null ? null : typeof v === 'object' ? v : double(v));
      hidden.set(this, { currentTime: time(init.currentTime), timelineTime: time(init.timelineTime) });
    }
  }
  define(AnimationPlaybackEvent.prototype, {
    get currentTime() { return of(this).currentTime; },
    get timelineTime() { return of(this).timelineTime; },
  });
  define(Element.prototype, {
    animate(keyframes, options) {
      need(arguments.length, 1, "Failed to execute 'animate' on 'Element'");
      const o = options !== null && typeof options === 'object' ? options : {};
      const effect = new KeyframeEffect(this, keyframes, options);
      const timeline = o.timeline === undefined ? documentTimeline : o.timeline;
      const range = [o.rangeStart, o.rangeEnd].map((v) => (v === undefined ? 'normal' : rangeBound(v)));
      const a = new Animation(effect, timeline);
      const s = of(a);
      s.range = range;
      if (o.id !== undefined) s.id = String(o.id);
      play(s, true);
      return a;
    },
    getAnimations(options) {
      const o = dictionary(options);
      const p = pseudo(o.pseudoElement);
      const subtree = !!o.subtree;
      return listAll((t, q) => (t === this ? subtree && p === null || p === q : subtree && p === null && this.contains(t)));
    },
  });
  const inTree = {
    getAnimations() {
      if (!(this instanceof Node)) fail('Illegal invocation');
      return listAll((t) => t.getRootNode() === this);
    },
  };
  define(Document.prototype, inTree);
  if (G.ShadowRoot) define(ShadowRoot.prototype, inTree);
  define(Document.prototype, {
    get timeline() {
      if (this === G.document) return documentTimeline;
      const w = this.defaultView;
      if (w && w !== G) return w.document.timeline;
      let t = foreign.get(this);
      if (!t) {
        foreign.set(this, t = new DocumentTimeline());
        of(t).document = this;
      }
      return t;
    },
  });
  const foreign = new WeakMap();
  const all = {
    AnimationTimeline, DocumentTimeline, ScrollTimeline, ViewTimeline, AnimationEffect, KeyframeEffect, Animation,
    CSSAnimation, CSSTransition, AnimationPlaybackEvent,
  };
  for (const [name, C] of Object.entries(all)) expose(name, C);
  const lengths = [[Animation, 0], [AnimationTimeline, 0], [DocumentTimeline, 0], [ScrollTimeline, 0], [AnimationEffect, 0],
    [CSSAnimation, 0], [CSSTransition, 0], [AnimationPlaybackEvent, 1], [KeyframeEffect, 1], [ViewTimeline, 1],
    [AnimationEffect.prototype.updateTiming, 0], [Element.prototype.animate, 1], [Element.prototype.getAnimations, 0]];
  for (const [f, value] of lengths) Object.defineProperty(f, 'length', { value, configurable: true });
})
