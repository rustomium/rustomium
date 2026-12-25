// The SVG DOM (https://svgwg.org/svg2-draft/), loaded on first use (see
// workers/lazy.rs, `Lazy::Svg`): the compatibility prelude installs a stub
// for each interface and member this defines; this defines them over those
// stubs, in place. The element interfaces are native (dom/svg.rs).
//
// There is no animation of attributes (SMIL), so the `animVal` of
// everything reads as its `baseVal`, and is read-only. The members of
// SVGAnimationElement that control an animation are not here for the same
// reason, nor are `currentScale` and `currentTranslate`, which nothing
// would apply.
//
// State is in private fields and in records reached through them, so the
// members of another object throw a TypeError as Web IDL asks.
(function (N) {
  'use strict';
  const G = globalThis;
  const SVG_NS = 'http://www.w3.org/2000/svg';
  const XLINK_NS = 'http://www.w3.org/1999/xlink';
  const { fround, min, max, sqrt, sin, cos, tan, PI } = Math;
  void G.DOMPoint; // (Loads geometry.js.)
  const geo = N.shared.geometry;
  const def = (o, name, desc) => {
    // Present unless it is the stub this replaces.
    if (N.isStub(o, name)) N.shared.def(o, name, desc);
  };
  const global = (name, value) => {
    if (N.isStub(G, name)) Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  };
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const invocation = () => { throw new TypeError('Illegal invocation'); };
  const need = (args, n, what) => {
    if (args.length < n) throw new TypeError(`Failed to execute '${what}': ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
  };
  const readonly = () => { throw new DOMException('The object is read-only.', 'NoModificationAllowedError'); };
  const outOfRange = (i, n) => { throw new DOMException(`The index provided (${i}) is not less than the length (${n}).`, 'IndexSizeError'); };
  const TOKEN = {};
  const consts = (C, prefix, names) => names.forEach((k, value) => {
    for (const o of [C, C.prototype]) Object.defineProperty(o, prefix + k, { value, enumerable: true });
  });
  // One object per (element, key), made on first read.
  const views = new WeakMap();
  const per = (el, key, make) => {
    let m = views.get(el);
    if (!m) { m = new Map(); views.set(el, m); }
    let v = m.get(key);
    if (v === undefined) { v = make(); m.set(key, v); }
    return v;
  };

  // ------------------------------------------------------------ numbers
  // A `float` argument.
  const float = (v) => {
    v = fround(+v);
    if (!Number.isFinite(v)) throw new TypeError('The provided float value is non-finite.');
    return v;
  };
  const MAX = fround(3.4028234663852886e+38);
  // A computed float, clamped.
  const clamp = (v) => (v !== v ? 0 : fround(min(MAX, max(-MAX, v))));
  // The shortest text of a float.
  const text = (v) => {
    v = fround(v);
    if (v === 0) return '0';
    for (let digits = 1; digits < 9; digits++) {
      const t = Number(v.toPrecision(digits));
      if (fround(t) === v) return String(t);
    }
    return String(Number(v.toPrecision(9)));
  };
  const NUM = '[+-]?(?:\\d*\\.\\d+|\\d+)(?:[eE][+-]?\\d+)?';
  const NUMBER = new RegExp(`^${NUM}$`);
  const DIMENSION = new RegExp(`^(${NUM})(%|[a-z]+)?$`, 'i');
  const number = (s) => {
    const t = s === null ? '' : s.trim();
    return NUMBER.test(t) ? clamp(Number(t)) : null;
  };
  const words = (s) => s.trim().split(/\s*,\s*|\s+/).filter(Boolean);
  const numbers = (s) => {
    const out = s === null ? [] : words(s).map(number);
    return out.includes(null) ? [] : out;
  };

  // ------------------------------------------------------------ values
  // A value object (SVGLength, SVGNumber, …) has a record: `read()` and
  // `write(value)`, `el` and `attr` (what its percentages and font units
  // refer to), `ro`, and `free`: whether it belongs to nothing (such an
  // object goes into a list itself, others as a copy).
  class Free {
    constructor(value) { this.value = value; this.list = null; }
    get free() { return this.list === null; }
    get ro() { return this.list !== null && this.list.ro; }
    get el() { return this.list && this.list.el; }
    get attr() { return this.list && this.list.attr; }
    read() {
      if (this.list) this.list.sync();
      return this.value;
    }
    write(value) {
      if (this.ro) readonly();
      if (this.list) this.list.sync();
      this.value = value;
      if (this.list) this.list.write();
    }
  }
  // The value of an attribute.
  class Reflected {
    constructor(el, attr, ro, parse, print) {
      this.el = el; this.attr = attr; this.ro = ro; this.parse = parse; this.print = print;
    }
    get free() { return false; }
    read() { return this.parse(this.el.getAttribute(this.attr)); }
    write(value) {
      if (this.ro) readonly();
      this.el.setAttribute(this.attr, this.print(value));
    }
  }

  // ------------------------------------------------------------ SVGLength
  // The value of a length: [number, unit type, unit].
  const UNITS = ['', '', '%', 'em', 'ex', 'px', 'cm', 'mm', 'in', 'pt', 'pc'];
  const PX = [1, 1, 0, 0, 0, 1, 96 / 2.54, 96 / 25.4, 96, 4 / 3, 16];
  const CSS_UNITS = ['rem', 'ch', 'ic', 'cap', 'lh', 'rlh', 'vw', 'vh', 'vi', 'vb', 'vmin', 'vmax', 'q',
    'cqw', 'cqh', 'cqi', 'cqb', 'cqmin', 'cqmax'];
  const parseLength = (s) => {
    const m = DIMENSION.exec(s.trim());
    if (!m) return null;
    const unit = (m[2] || '').toLowerCase();
    const type = unit ? UNITS.indexOf(unit) : 1;
    // CSS units without an SVGLength type are "unknown".
    if (type < 0) return CSS_UNITS.includes(unit) ? [clamp(Number(m[1])), 0, unit] : null;
    return [clamp(Number(m[1])), type, unit];
  };
  const printLength = ([v, , unit]) => text(v) + unit;
  const styleOf = (el) => (el && el.isConnected ? getComputedStyle(el) : null);
  const px = (v, dflt) => { const n = parseFloat(v); return Number.isFinite(n) ? n : dflt; };
  const viewportOf = (el) => {
    for (let p = el.parentNode; p; p = p.parentNode) {
      if (p.namespaceURI !== SVG_NS) return null;
      if (p.localName === 'svg') return p;
      if (p.localName === 'foreignObject') return null;
    }
    return null;
  };
  // The size of the viewport `el` makes for its descendants, in the space
  // its viewBox makes.
  const viewportSize = (el) => {
    const vb = numbers(el.getAttribute('viewBox'));
    if (vb.length === 4) return [vb[2], vb[3]];
    if (!viewportOf(el)) {
      const cs = styleOf(el);
      if (cs && /px$/.test(cs.width) && /px$/.test(cs.height)) return [px(cs.width, 0), px(cs.height, 0)];
    }
    return [el.width.baseVal.value, el.height.baseVal.value];
  };
  const HORIZONTAL = /^(x|x1|x2|cx|fx|width|rx|refX|dx|markerWidth|startOffset|textLength)$/;
  const VERTICAL = /^(y|y1|y2|cy|fy|height|ry|refY|dy|markerHeight)$/;
  // What 100% of `attr` on `el` is.
  const basis = (el, attr) => {
    let w = 100, h = 100;
    const vp = el && viewportOf(el);
    if (vp) {
      [w, h] = viewportSize(vp);
    } else if (el && el.parentElement && el.localName === 'svg') {
      // The outermost element: of its containing block.
      const cs = styleOf(el.parentElement);
      w = cs ? px(cs.width, innerWidth) : 300;
      h = cs ? px(cs.height, innerHeight) : 150;
    } else if (el && el.isConnected && el.localName === 'svg') {
      w = innerWidth; h = innerHeight;
    }
    if (HORIZONTAL.test(attr)) return w;
    if (VERTICAL.test(attr)) return h;
    return sqrt((w * w + h * h) / 2);
  };
  // The size of a unit (as rustomium-style has the font units).
  const unitSize = ({ el, attr }, type, unit) => {
    if (type === 2) return basis(el, attr) / 100;
    const font = (e) => { const cs = styleOf(e); return cs ? px(cs.fontSize, 16) : 16; };
    const line = (e) => { const cs = styleOf(e); return cs ? px(cs.lineHeight, font(e) * 1.2) : 19.2; };
    if (type === 3) return font(el);
    if (type === 4) return font(el) / 2;
    if (type !== 0) return PX[type];
    const root = document.documentElement;
    switch (unit) {
      case 'rem': return font(root);
      case 'ch': return font(el) / 2;
      case 'ic': return font(el);
      case 'cap': return font(el) * 0.7;
      case 'lh': return line(el);
      case 'rlh': return line(root);
      case 'vw': case 'vi': return innerWidth / 100;
      case 'vh': case 'vb': return innerHeight / 100;
      case 'vmin': return min(innerWidth, innerHeight) / 100;
      case 'vmax': return max(innerWidth, innerHeight) / 100;
      case 'q': return 96 / 101.6;
      case 'cqw': case 'cqi': return containerSize(el, false) / 100;
      case 'cqh': case 'cqb': return containerSize(el, true) / 100;
      case 'cqmin': return min(containerSize(el, false), containerSize(el, true)) / 100;
      case 'cqmax': return max(containerSize(el, false), containerSize(el, true)) / 100;
      default: return 1;
    }
  };
  // The content size of the query container of `el` for one axis (the
  // viewport's without one).
  const containerSize = (el, vertical) => {
    for (let p = el; (p = p && p.parentElement);) {
      const cs = styleOf(p);
      if (!cs) break;
      if (!(vertical ? /(^| )size/ : /size/).test(cs.containerType)) continue;
      const [size, a, b] = vertical ? [p.clientHeight, cs.paddingTop, cs.paddingBottom] : [p.clientWidth, cs.paddingLeft, cs.paddingRight];
      return size - px(a, 0) - px(b, 0);
    }
    return vertical ? innerHeight : innerWidth;
  };
  const unitArgument = (type, last) => {
    type &= 0xffff;
    if (!(type >= 1 && type <= last)) throw new DOMException('The unit type is not supported.', 'NotSupportedError');
    return type;
  };
  let lengthRecord;
  class SVGLength {
    #r;
    constructor(token = null, record) { if (token !== TOKEN) illegal(); this.#r = record; }
    static { lengthRecord = (o) => (#r in o ? o.#r : null); }
    get unitType() { return this.#r.read()[1]; }
    get value() { const r = this.#r, [v, type, unit] = r.read(); return clamp(v * unitSize(r, type, unit)); }
    set value(v) {
      const r = this.#r;
      v = float(v);
      if (r.ro) readonly();
      const [, type, unit] = r.read();
      const size = unitSize(r, type, unit);
      if (size === 0) r.write([v, 1, '']); else r.write([clamp(v / size), type, unit]);
    }
    get valueInSpecifiedUnits() { return this.#r.read()[0]; }
    set valueInSpecifiedUnits(v) {
      const r = this.#r;
      v = float(v);
      const [, type, unit] = r.read();
      r.write([v, type, unit]);
    }
    get valueAsString() { return printLength(this.#r.read()); }
    set valueAsString(s) {
      const r = this.#r;
      s = String(s);
      if (r.ro) readonly();
      const v = parseLength(s);
      if (!v) throw new DOMException(`The value provided ('${s}') is invalid.`, 'SyntaxError');
      r.write(v);
    }
    newValueSpecifiedUnits(unitType, valueInSpecifiedUnits) {
      const r = this.#r;
      need(arguments, 2, 'newValueSpecifiedUnits');
      const v = float(valueInSpecifiedUnits);
      if (r.ro) readonly();
      const type = unitArgument(unitType, 10);
      r.write([v, type, UNITS[type]]);
    }
    convertToSpecifiedUnits(unitType) {
      const r = this.#r;
      need(arguments, 1, 'convertToSpecifiedUnits');
      if (r.ro) readonly();
      const type = unitArgument(unitType, 10);
      const [v, old, unit] = r.read();
      const size = unitSize(r, type, UNITS[type]);
      r.write([size === 0 ? 0 : clamp(v * unitSize(r, old, unit) / size), type, UNITS[type]]);
    }
  }
  consts(SVGLength, 'SVG_LENGTHTYPE_', ['UNKNOWN', 'NUMBER', 'PERCENTAGE', 'EMS', 'EXS', 'PX', 'CM', 'MM', 'IN', 'PT', 'PC']);

  // ------------------------------------------------------------ SVGAngle
  // The value of an angle: [number, unit type, unit].
  const ANGLES = ['', '', 'deg', 'rad', 'grad'];
  const DEGREES = [1, 1, 1, 180 / PI, 0.9];
  const parseAngle = (s) => {
    const m = DIMENSION.exec(s.trim());
    if (!m) return null;
    const unit = (m[2] || '').toLowerCase();
    if (unit === 'turn') return [clamp(Number(m[1])), 0, unit];
    const type = unit ? ANGLES.indexOf(unit) : 1;
    return type < 0 ? null : [clamp(Number(m[1])), type, unit];
  };
  const degrees = ([v, type, unit]) => clamp(v * (unit === 'turn' ? 360 : DEGREES[type]));
  let angleRecord;
  class SVGAngle {
    #r;
    constructor(token = null, record) { if (token !== TOKEN) illegal(); this.#r = record; }
    static { angleRecord = (o) => (#r in o ? o.#r : null); }
    get unitType() { return this.#r.read()[1]; }
    get value() { return degrees(this.#r.read()); }
    set value(v) {
      const r = this.#r;
      v = float(v);
      const [, type, unit] = r.read();
      r.write([clamp(v / (unit === 'turn' ? 360 : DEGREES[type])), type, unit]);
    }
    get valueInSpecifiedUnits() { return this.#r.read()[0]; }
    set valueInSpecifiedUnits(v) {
      const r = this.#r;
      v = float(v);
      const [, type, unit] = r.read();
      r.write([v, type, unit]);
    }
    get valueAsString() { return printLength(this.#r.read()); }
    set valueAsString(s) {
      const r = this.#r;
      s = String(s);
      if (r.ro) readonly();
      const v = parseAngle(s);
      if (!v) throw new DOMException(`The value provided ('${s}') is invalid.`, 'SyntaxError');
      r.write(v);
    }
    newValueSpecifiedUnits(unitType, valueInSpecifiedUnits) {
      const r = this.#r;
      need(arguments, 2, 'newValueSpecifiedUnits');
      const v = float(valueInSpecifiedUnits);
      if (r.ro) readonly();
      const type = unitArgument(unitType, 4);
      r.write([v, type, ANGLES[type]]);
    }
    convertToSpecifiedUnits(unitType) {
      const r = this.#r;
      need(arguments, 1, 'convertToSpecifiedUnits');
      if (r.ro) readonly();
      const type = unitArgument(unitType, 4);
      const [v, from, unit] = r.read();
      // (Clamped once: `degrees()` may overflow where the result does not.)
      r.write([clamp(v * ((unit === 'turn' ? 360 : DEGREES[from]) / DEGREES[type])), type, ANGLES[type]]);
    }
  }
  consts(SVGAngle, 'SVG_ANGLETYPE_', ['UNKNOWN', 'UNSPECIFIED', 'DEG', 'RAD', 'GRAD']);

  // ------------------------------------------------------------ SVGNumber
  let numberRecord;
  class SVGNumber {
    #r;
    constructor(token = null, record) { if (token !== TOKEN) illegal(); this.#r = record; }
    static { numberRecord = (o) => (#r in o ? o.#r : null); }
    get value() { return this.#r.read(); }
    set value(v) { const r = this.#r; r.write(float(v)); }
  }

  // ------------------------------------------------------------ SVGPoint
  // A DOMPoint; its record is made when it goes into a list.
  const points = new WeakMap();
  const bindPoint = (p, r) => {
    points.set(p, r);
    geo.setLive(p, {
      read(c) { [c[0], c[1]] = r.read(); },
      write(c, i, v) {
        if (r.ro) readonly();
        if (i > 1) { c[i] = v; return; }
        const value = r.read().slice();
        value[i] = v;
        r.write(value);
      },
    });
    return r;
  };
  const pointRecord = (p) => points.get(p) || bindPoint(p, new Free(geo.coords(p).slice(0, 2)));
  const parsePoints = (s) => {
    // Nothing if there is an error; a last x without a y is left out.
    const out = [];
    const re = new RegExp(`\\s*(,?)\\s*(${NUM})`, 'y');
    let end = 0;
    for (let m; (m = re.exec(s));) {
      if (m[1] && !out.length) return [];
      out.push(clamp(Number(m[2])));
      end = re.lastIndex;
    }
    if (!/^\s*(,\s*)?$/.test(s.slice(end))) return [];
    const list = [];
    for (let i = 0; i + 1 < out.length; i += 2) list.push([out[i], out[i + 1]]);
    return list;
  };

  // ------------------------------------------------------------ SVGTransform
  // The value of a transform: { type, angle, m: [a, b, c, d, e, f], cx, cy }.
  const TYPES = ['UNKNOWN', 'MATRIX', 'TRANSLATE', 'SCALE', 'ROTATE', 'SKEWX', 'SKEWY'];
  const T = {
    matrix: (m) => ({ type: 1, angle: 0, m }),
    translate: (x, y) => ({ type: 2, angle: 0, m: [1, 0, 0, 1, x, y] }),
    scale: (x, y) => ({ type: 3, angle: 0, m: [x, 0, 0, y, 0, 0] }),
    rotate(angle, cx, cy) {
      const a = angle * PI / 180, c = cos(a), s = sin(a);
      return { type: 4, angle, cx, cy, m: [c, s, -s, c, cx - c * cx + s * cy, cy - s * cx - c * cy] };
    },
    skewX: (angle) => ({ type: 5, angle, m: [1, 0, tan(angle * PI / 180), 1, 0, 0] }),
    skewY: (angle) => ({ type: 6, angle, m: [1, tan(angle * PI / 180), 0, 1, 0, 0] }),
  };
  const printTransform = ({ type, angle, m, cx, cy }) => {
    switch (type) {
      case 2: return `translate(${text(m[4])} ${text(m[5])})`;
      case 3: return `scale(${text(m[0])} ${text(m[3])})`;
      case 4: return cx || cy ? `rotate(${text(angle)} ${text(cx)} ${text(cy)})` : `rotate(${text(angle)})`;
      case 5: return `skewX(${text(angle)})`;
      case 6: return `skewY(${text(angle)})`;
      default: return `matrix(${m.map(text).join(' ')})`;
    }
  };
  // The transforms of a <transform-list>; none if it is invalid.
  const parseTransforms = (s) => {
    const out = [];
    const re = /[\s,]*(matrix|translate|scale|rotate|skewX|skewY)\s*\(([^()]*)\)\s*/y;
    let end = 0;
    for (let m; (m = re.exec(s)); end = re.lastIndex) {
      const a = numbers(m[2]);
      const n = a.length;
      if (m[1] === 'matrix' && n === 6) out.push(T.matrix(a));
      else if (m[1] === 'translate' && (n === 1 || n === 2)) out.push(T.translate(a[0], a[1] ?? 0));
      else if (m[1] === 'scale' && (n === 1 || n === 2)) out.push(T.scale(a[0], a[1] ?? a[0]));
      else if (m[1] === 'rotate' && (n === 1 || n === 3)) out.push(T.rotate(a[0], a[1] ?? 0, a[2] ?? 0));
      else if ((m[1] === 'skewX' || m[1] === 'skewY') && n === 1) out.push(T[m[1]](a[0]));
      else return [];
    }
    return s.slice(end).trim() === '' ? out : [];
  };
  const m2d = (m) => [m[0], m[1], 0, 0, m[2], m[3], 0, 0, 0, 0, 1, 0, m[4], m[5], 0, 1];
  const times = (a, b) => [
    a[0] * b[0] + a[2] * b[1], a[1] * b[0] + a[3] * b[1], a[0] * b[2] + a[2] * b[3], a[1] * b[2] + a[3] * b[3],
    a[0] * b[4] + a[2] * b[5] + a[4], a[1] * b[4] + a[3] * b[5] + a[5],
  ];
  const inverse = ([a, b, c, d, e, f]) => {
    const det = a * d - b * c;
    return det === 0 || !Number.isFinite(det) ? null
      : [d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det];
  };
  const at = (m, x, y) => [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]];
  let transformRecord;
  class SVGTransform {
    #r;
    #matrix = null;
    constructor(token = null, record) { if (token !== TOKEN) illegal(); this.#r = record; }
    static { transformRecord = (o) => (#r in o ? o.#r : null); }
    get type() { return this.#r.read().type; }
    get matrix() {
      const r = this.#r;
      return this.#matrix || (this.#matrix = geo.liveMatrix({
        read: () => m2d(r.read().m),
        write: (m) => r.write(T.matrix([m[0], m[1], m[4], m[5], m[12], m[13]])),
      }));
    }
    get angle() { return fround(this.#r.read().angle); }
    setMatrix(matrix = {}) { const r = this.#r; r.write(T.matrix(geo.matrix2d(matrix))); }
    setTranslate(tx, ty) { const r = this.#r; need(arguments, 2, 'setTranslate'); r.write(T.translate(float(tx), float(ty))); }
    setScale(sx, sy) { const r = this.#r; need(arguments, 2, 'setScale'); r.write(T.scale(float(sx), float(sy))); }
    setRotate(angle, cx, cy) { const r = this.#r; need(arguments, 3, 'setRotate'); r.write(T.rotate(float(angle), float(cx), float(cy))); }
    setSkewX(angle) { const r = this.#r; need(arguments, 1, 'setSkewX'); r.write(T.skewX(float(angle))); }
    setSkewY(angle) { const r = this.#r; need(arguments, 1, 'setSkewY'); r.write(T.skewY(float(angle))); }
  }
  consts(SVGTransform, 'SVG_TRANSFORM_', TYPES);
  const newTransform = (value) => new SVGTransform(TOKEN, new Free(value));

  // ------------------------------------------------------------ lists
  // What the items of a list interface are: `parse` and `join` the
  // attribute, `make` an object for a record, `record` of an object
  // (null: another type).
  const of = (C, record) => ({ make: (r) => new C(TOKEN, r), record: (v) => (v !== null && typeof v === 'object' ? record(v) : null) });
  const KINDS = {
    SVGNumberList: { item: 'SVGNumber', ...of(SVGNumber, numberRecord), parse: numbers, print: text, separator: ' ' },
    SVGLengthList: {
      item: 'SVGLength', ...of(SVGLength, lengthRecord),
      parse(s) { const out = words(s).map(parseLength); return out.includes(null) ? [] : out; },
      print: printLength, separator: ' ',
    },
    SVGPointList: {
      item: 'SVGPoint',
      make(r) { const p = new DOMPoint(...r.value); bindPoint(p, r); return p; },
      record: (v) => (v !== null && typeof v === 'object' && geo.isPoint(v) ? pointRecord(v) : null),
      parse: parsePoints, print: ([x, y]) => `${text(x)} ${text(y)}`, separator: ' ',
    },
    SVGTransformList: {
      item: 'SVGTransform', ...of(SVGTransform, transformRecord),
      parse: parseTransforms, print: printTransform, separator: ' ',
    },
    SVGStringList: { item: null, parse: words, print: String, separator: ' ' },
  };
  // The list an attribute holds (https://svgwg.org/svg2-draft/types.html#ListInterfaces):
  // items are [record, object] (objects are made when asked for), or
  // strings. Read again when the attribute is not what it was: the items
  // stay, with the new values; those past the end leave the list.
  class List {
    constructor(el, attr, kind, ro, separator) {
      this.el = el; this.attr = attr; this.kind = kind; this.ro = ro;
      this.separator = separator || kind.separator;
      this.items = []; this.seen = null;
    }
    sync() {
      const now = this.el.getAttribute(this.attr);
      if (now === this.seen) return this.items;
      this.seen = now;
      const kind = this.kind, items = this.items;
      const values = now === null ? [] : kind.parse(now);
      if (kind.item === null) {
        // (A comma-separated one keeps its empty tokens.)
        return (this.items = now !== null && this.separator !== ' ' ? now.split(',').map((t) => t.trim()) : values);
      }
      while (items.length > values.length) this.drop(items.pop());
      values.forEach((v, i) => {
        if (i < items.length) { items[i][0].value = v; return; }
        const r = new Free(v);
        r.list = this;
        items.push([r, null]);
      });
      return items;
    }
    drop(item) { if (this.kind.item !== null) item[0].list = null; }
    write() {
      const { kind } = this;
      this.seen = this.items.map((i) => kind.print(kind.item === null ? i : i[0].value)).join(this.separator);
      this.el.setAttribute(this.attr, this.seen);
    }
    get(i) {
      const items = this.sync();
      if (i >= items.length) return undefined;
      const item = items[i];
      if (this.kind.item === null) return item;
      return item[1] || (item[1] = this.kind.make(item[0]));
    }
    // The item for an argument.
    argument(v) {
      const { kind } = this;
      if (kind.item === null) return String(v);
      const r = kind.record(v);
      if (!r) throw new TypeError(`The provided value is not of type '${kind.item}'.`);
      return [r, v];
    }
    // Makes it an item of this list: a copy unless it belongs to nothing.
    adopt(item) {
      if (this.kind.item === null) return item;
      if (!item[0].free) item = [new Free(item[0].read()), null];
      item[0].list = this;
      return item;
    }
  }
  const lists = new WeakMap(); // From a list object.
  const INDEX = /^(?:0|[1-9]\d{0,9})$/;
  const indexed = {
    get(t, k, self) { return typeof k === 'string' && INDEX.test(k) ? lists.get(t).get(Number(k)) : Reflect.get(t, k, self); },
    has(t, k) { return typeof k === 'string' && INDEX.test(k) ? Number(k) < lists.get(t).sync().length : Reflect.has(t, k); },
    ownKeys(t) { return [...lists.get(t).sync().keys()].map(String).concat(Reflect.ownKeys(t)); },
    getOwnPropertyDescriptor(t, k) {
      if (typeof k !== 'string' || !INDEX.test(k)) return Reflect.getOwnPropertyDescriptor(t, k);
      const value = lists.get(t).get(Number(k));
      return value === undefined ? undefined : { value, writable: true, enumerable: true, configurable: true };
    },
    set(t, k, v, self) {
      if (typeof k !== 'string' || !INDEX.test(k)) return Reflect.set(t, k, v, self);
      replace(lists.get(t), v, Number(k));
      return true;
    },
    defineProperty(t, k, d) {
      if (typeof k !== 'string' || !INDEX.test(k)) return Reflect.defineProperty(t, k, d);
      if (!('value' in d)) return false;
      replace(lists.get(t), d.value, Number(k));
      return true;
    },
    deleteProperty(t, k) {
      return typeof k === 'string' && INDEX.test(k) ? Number(k) >= lists.get(t).sync().length : Reflect.deleteProperty(t, k);
    },
  };
  const replace = (l, v, i) => {
    const item = l.argument(v);
    if (l.ro) readonly();
    const items = l.sync();
    if (i >= items.length) outOfRange(i, items.length);
    const mine = l.adopt(item);
    l.drop(items[i]);
    if (l.kind.item !== null) mine[0].list = l;
    items[i] = mine;
    l.write();
    return l.get(i);
  };
  // The list classes: the same members, each for its own objects.
  const listClass = (name) => {
    const kind = KINDS[name];
    const list = (o) => {
      const l = lists.get(o);
      if (!l || l.kind !== kind) invocation();
      return l;
    };
    const change = (l) => { if (l.ro) readonly(); return l.sync(); };
    return { [name]: class {
      constructor(token = null, l) {
        if (token !== TOKEN) illegal();
        lists.set(this, l);
        const self = new Proxy(this, indexed);
        lists.set(self, l);
        return self;
      }
      get length() { return list(this).sync().length; }
      get numberOfItems() { return list(this).sync().length; }
      clear() {
        const l = list(this), items = change(l);
        items.forEach((i) => l.drop(i));
        l.items = [];
        l.write();
      }
      initialize(newItem) {
        const l = list(this);
        need(arguments, 1, 'initialize');
        const item = l.argument(newItem);
        const items = change(l), mine = l.adopt(item);
        items.forEach((i) => l.drop(i));
        if (kind.item !== null) mine[0].list = l;
        l.items = [mine];
        l.write();
        return l.get(0);
      }
      getItem(index) {
        const l = list(this);
        need(arguments, 1, 'getItem');
        index >>>= 0;
        const item = l.get(index);
        if (item === undefined) outOfRange(index, l.items.length);
        return item;
      }
      insertItemBefore(newItem, index) {
        const l = list(this);
        need(arguments, 2, 'insertItemBefore');
        const item = l.argument(newItem);
        index >>>= 0;
        const items = change(l);
        index = min(index, items.length);
        items.splice(index, 0, l.adopt(item));
        l.write();
        return l.get(index);
      }
      replaceItem(newItem, index) {
        const l = list(this);
        need(arguments, 2, 'replaceItem');
        return replace(l, newItem, index >>> 0);
      }
      removeItem(index) {
        const l = list(this);
        need(arguments, 1, 'removeItem');
        index >>>= 0;
        const items = change(l);
        if (index >= items.length) outOfRange(index, items.length);
        const old = l.get(index);
        l.drop(items[index]);
        items.splice(index, 1);
        l.write();
        return old;
      }
      appendItem(newItem) {
        const l = list(this);
        need(arguments, 1, 'appendItem');
        const item = l.argument(newItem);
        const items = change(l);
        items.push(l.adopt(item));
        l.write();
        return l.get(items.length - 1);
      }
    } }[name];
  };
  const LISTS = {};
  for (const name of Object.keys(KINDS)) {
    LISTS[name] = listClass(name);
    Object.defineProperty(LISTS[name].prototype, Symbol.iterator, {
      value: Array.prototype[Symbol.iterator], writable: true, configurable: true, enumerable: false,
    });
  }
  const { SVGTransformList } = LISTS;
  {
    const list = (o) => {
      const l = lists.get(o);
      if (!l || l.kind !== KINDS.SVGTransformList) invocation();
      return l;
    };
    const P = SVGTransformList.prototype;
    const method = (f) => Object.defineProperty(P, f.name, { value: f, writable: true, configurable: true, enumerable: true });
    method({ createSVGTransformFromMatrix(matrix = {}) { list(this); return newTransform(T.matrix(geo.matrix2d(matrix))); } }.createSVGTransformFromMatrix);
    method({
      consolidate() {
        const l = list(this);
        if (l.ro) readonly();
        const items = l.sync();
        if (items.length === 0) return null;
        return this.initialize(newTransform(T.matrix(items.map((i) => i[0].value.m).reduce(times))));
      },
    }.consolidate);
  }
  const newList = (el, name, attr, ro, separator) =>
    new LISTS[name](TOKEN, new List(el, attr, KINDS[name], ro, separator));

  // ------------------------------------------------------------ animated values
  // `baseVal` and `animVal` are objects: made by `make(readonly)`.
  const pair = (name) => ({ [name]: class {
    #make;
    #base = null;
    #anim = null;
    constructor(token = null, make) { if (token !== TOKEN) illegal(); this.#make = make; }
    get baseVal() { return this.#base || (this.#base = this.#make(false)); }
    get animVal() { return this.#anim || (this.#anim = this.#make(true)); }
  } })[name];
  const SVGAnimatedLength = pair('SVGAnimatedLength');
  const SVGAnimatedAngle = pair('SVGAnimatedAngle');
  const SVGAnimatedRect = pair('SVGAnimatedRect');
  const SVGAnimatedPreserveAspectRatio = pair('SVGAnimatedPreserveAspectRatio');
  const SVGAnimatedNumberList = pair('SVGAnimatedNumberList');
  const SVGAnimatedLengthList = pair('SVGAnimatedLengthList');
  const SVGAnimatedTransformList = pair('SVGAnimatedTransformList');

  // `baseVal` and `animVal` are values: `get()` and `set(v)`, which
  // converts its argument.
  const value = (name) => ({ [name]: class {
    #v;
    constructor(token = null, v) { if (token !== TOKEN) illegal(); this.#v = v; }
    get baseVal() { return this.#v.get(); }
    set baseVal(v) { this.#v.set(v); }
    get animVal() { return this.#v.get(); }
  } })[name];
  const SVGAnimatedString = value('SVGAnimatedString');
  const SVGAnimatedEnumeration = value('SVGAnimatedEnumeration');
  const SVGAnimatedNumber = value('SVGAnimatedNumber');
  const SVGAnimatedInteger = value('SVGAnimatedInteger');
  const SVGAnimatedBoolean = value('SVGAnimatedBoolean');

  const ALIGN = ['none', 'xMinYMin', 'xMidYMin', 'xMaxYMin', 'xMinYMid', 'xMidYMid', 'xMaxYMid', 'xMinYMax', 'xMidYMax', 'xMaxYMax'];
  class SVGPreserveAspectRatio {
    #el;
    #ro;
    constructor(token = null, el, ro) { if (token !== TOKEN) illegal(); this.#el = el; this.#ro = ro; }
    // [align, meetOrSlice] as the constants; xMidYMid meet for a missing or
    // invalid attribute.
    #get() {
      const m = /^\s*(\w+)(?:\s+(meet|slice))?\s*$/.exec(this.#el.getAttribute('preserveAspectRatio') || '');
      const i = m ? ALIGN.indexOf(m[1]) : -1;
      return i < 0 ? [6, 1] : [i + 1, m[2] === 'slice' ? 2 : 1];
    }
    #set(align, mos) {
      if (this.#ro) readonly();
      if (!(align >= 1 && align <= 10 && mos >= 1 && mos <= 2)) throw new TypeError('The enumeration value provided is out of range.');
      this.#el.setAttribute('preserveAspectRatio', ALIGN[align - 1] + (mos === 2 ? ' slice' : ' meet'));
    }
    get align() { return this.#get()[0]; }
    set align(v) { const old = this.#get(); this.#set(v & 0xffff, old[1]); }
    get meetOrSlice() { return this.#get()[1]; }
    set meetOrSlice(v) { const old = this.#get(); this.#set(old[0], v & 0xffff); }
  }
  consts(SVGPreserveAspectRatio, 'SVG_PRESERVEASPECTRATIO_', ['UNKNOWN', ...ALIGN.map((k) => k.toUpperCase())]);
  consts(SVGPreserveAspectRatio, 'SVG_MEETORSLICE_', ['UNKNOWN', 'MEET', 'SLICE']);
  class SVGUnitTypes { constructor() { illegal(); } }
  consts(SVGUnitTypes, 'SVG_UNIT_TYPE_', ['UNKNOWN', 'USERSPACEONUSE', 'OBJECTBOUNDINGBOX']);

  // ------------------------------------------------------------ reflection
  // `viewBox` as a DOMRect whose numbers are read from the attribute.
  const viewBox = (el, ro) => {
    const box = Object.defineProperty({}, 'length', { value: 4 });
    const read = () => { const v = numbers(el.getAttribute('viewBox')); return v.length === 4 ? v : [0, 0, 0, 0]; };
    for (let i = 0; i < 4; i++) {
      Object.defineProperty(box, i, {
        get: () => read()[i],
        set(v) {
          if (ro) readonly();
          const all = read();
          all[i] = v;
          el.setAttribute('viewBox', all.map(text).join(' '));
        },
      });
    }
    return geo.rect(box);
  };
  // `href`, or the deprecated `xlink:href`.
  const href = (el) => ({
    get: () => el.getAttribute('href') ?? el.getAttributeNS(XLINK_NS, 'href') ?? '',
    set(v) {
      v = N.isElement(el, 'SVGScriptElement') ? N.trustedString(v, 'TrustedScriptURL', 'SVGScriptElement href') : String(v);
      if (!el.hasAttribute('href') && el.hasAttributeNS(XLINK_NS, 'href')) el.setAttributeNS(XLINK_NS, 'xlink:href', v);
      else el.setAttribute('href', v);
    },
  });
  const listPair = (C, name) => (el, attr) => new C(TOKEN, (ro) => newList(el, name, attr, ro));
  const NON_NEGATIVE = /^(width|height|r|rx|ry|fr|markerWidth|markerHeight|textLength)$/;
  // The view of a kind over attribute `attr` of `el`.
  const MAKE = {
    string: (el, attr) => new SVGAnimatedString(TOKEN, attr === 'href' ? href(el) : {
      get: () => el.getAttribute(attr) ?? '',
      set(v) { el.setAttribute(attr, String(v)); },
    }),
    enum: (el, attr, keys, dflt) => new SVGAnimatedEnumeration(TOKEN, {
      get() {
        const i = keys.indexOf((el.getAttribute(attr) ?? '').trim());
        return i < 0 ? dflt : i + 1;
      },
      set(v) {
        v &= 0xffff;
        if (!(v >= 1 && v <= keys.length)) throw new TypeError('The enumeration value provided is out of range.');
        el.setAttribute(attr, keys[v - 1]);
      },
    }),
    // A number, or one of the two numbers of a "x [y]" attribute (`part`
    // 0 or 1; y defaults to x).
    number: (el, attr, dflt, part) => new SVGAnimatedNumber(TOKEN, parts(el, attr, dflt, part, float)),
    integer: (el, attr, dflt, part) => new SVGAnimatedInteger(TOKEN, parts(el, attr, dflt, part, (v) => v | 0)),
    // A number or percentage.
    fraction: (el, attr) => new SVGAnimatedNumber(TOKEN, {
      get() { const l = parseLength(el.getAttribute(attr) ?? ''); return !l || l[1] > 2 || l[1] < 1 ? 0 : l[1] === 2 ? fround(l[0] / 100) : l[0]; },
      set(v) { el.setAttribute(attr, text(float(v))); },
    }),
    boolean: (el, attr) => new SVGAnimatedBoolean(TOKEN, {
      get: () => (el.getAttribute(attr) || '').trim() === 'true',
      set(v) { el.setAttribute(attr, v ? 'true' : 'false'); },
    }),
    length(el, attr, dflt) {
      const parse = (s) => {
        const v = s === null ? null : parseLength(s);
        if (v && !(v[0] < 0 && NON_NEGATIVE.test(attr))) return v;
        // (`fx` and `fy` are `cx` and `cy` when missing.)
        return typeof dflt === 'function' ? dflt(el) : parseLength(dflt);
      };
      return new SVGAnimatedLength(TOKEN, (ro) => new SVGLength(TOKEN, new Reflected(el, attr, ro, parse, printLength)));
    },
    rect: (el) => new SVGAnimatedRect(TOKEN, (ro) => viewBox(el, ro)),
    aspect: (el) => new SVGAnimatedPreserveAspectRatio(TOKEN, (ro) => new SVGPreserveAspectRatio(TOKEN, el, ro)),
    numbers: listPair(SVGAnimatedNumberList, 'SVGNumberList'),
    lengths: listPair(SVGAnimatedLengthList, 'SVGLengthList'),
    transforms: listPair(SVGAnimatedTransformList, 'SVGTransformList'),
    points: (el, attr, ro) => newList(el, 'SVGPointList', attr, ro),
    strings: (el, attr, separator) => newList(el, 'SVGStringList', attr, false, separator),
  };
  const parts = (el, attr, dflt, part, convert) => {
    const pairOf = () => {
      const l = numbers(el.getAttribute(attr));
      if (convert !== float && !l.every(Number.isInteger)) return null;
      return l.length === 1 || (l.length === 2 && part !== undefined) ? l : null;
    };
    return {
      get() {
        const l = pairOf();
        if (!l) return dflt;
        const v = part === 1 ? l[1] ?? l[0] : l[0];
        return convert === float ? v : Math.trunc(v);
      },
      set(v) {
        v = convert(v);
        if (part === undefined) { el.setAttribute(attr, text(v)); return; }
        const l = pairOf() || [dflt, dflt];
        const both = [l[0], l[1] ?? l[0]];
        both[part] = v;
        el.setAttribute(attr, `${text(both[0])} ${text(both[1])}`);
      },
    };
  };
  const on = (el, iface) => { if (!N.isElement(el, iface)) invocation(); return el; };
  // Attributes of an interface: [kind, content attribute, extra…].
  const reflect = (iface, props) => {
    const proto = G[iface].prototype;
    for (const name of Object.keys(props)) {
      const [kind, attr, a, b] = props[name];
      def(proto, name, { get() { return per(on(this, iface), name, () => MAKE[kind](this, attr, a, b)); }, set: undefined });
    }
  };
  // Plain accessors and operations (an object literal).
  const members = (iface, source) => {
    const proto = G[iface].prototype;
    for (const [name, d] of Object.entries(Object.getOwnPropertyDescriptors(source))) def(proto, name, d);
  };

  const ANGLE_ZERO = [0, 1, ''];
  reflect('SVGElement', { className: ['string', 'class'] });
  members('SVGElement', {
    get ownerSVGElement() { return viewportOf(on(this, 'SVGElement')); },
    get viewportElement() { return viewportOf(on(this, 'SVGElement')); },
  });
  const TESTS = { requiredExtensions: ['strings', 'requiredExtensions', ' '], systemLanguage: ['strings', 'systemLanguage', ', '] };
  reflect('SVGGraphicsElement', { transform: ['transforms', 'transform'], ...TESTS });
  reflect('SVGAnimationElement', TESTS);
  members('SVGAnimationElement', {
    get targetElement() {
      on(this, 'SVGAnimationElement');
      const link = href(this).get();
      const target = !link ? this.parentNode : /^#./.test(link) ? this.getRootNode().getElementById?.(link.slice(1)) : null;
      return target && N.isElement(target, 'SVGElement') ? target : null;
    },
  });
  for (const i of ['SVGUseElement', 'SVGImageElement', 'SVGAElement', 'SVGGradientElement', 'SVGPatternElement',
    'SVGTextPathElement', 'SVGScriptElement', 'SVGFEImageElement', 'SVGMPathElement']) reflect(i, { href: ['string', 'href'] });
  for (const i of ['SVGSVGElement', 'SVGSymbolElement', 'SVGMarkerElement', 'SVGPatternElement', 'SVGViewElement']) {
    reflect(i, { viewBox: ['rect'], preserveAspectRatio: ['aspect'] });
  }
  for (const i of ['SVGImageElement', 'SVGFEImageElement']) reflect(i, { preserveAspectRatio: ['aspect'] });
  const lengths = (names, dflt = '0') => Object.fromEntries(names.map((n) => [n, ['length', n, dflt]]));
  const BOX = ['x', 'y', 'width', 'height'];
  reflect('SVGSVGElement', { ...lengths(['x', 'y']), ...lengths(['width', 'height'], '100%') });
  for (const i of ['SVGUseElement', 'SVGImageElement', 'SVGForeignObjectElement', 'SVGPatternElement', 'SVGRectElement']) reflect(i, lengths(BOX));
  for (const i of ['SVGFilterElement', 'SVGMaskElement']) reflect(i, { ...lengths(['x', 'y'], '-10%'), ...lengths(['width', 'height'], '120%') });
  reflect('SVGGeometryElement', { pathLength: ['number', 'pathLength', 0] });
  reflect('SVGRectElement', lengths(['rx', 'ry']));
  reflect('SVGCircleElement', lengths(['cx', 'cy', 'r']));
  reflect('SVGEllipseElement', lengths(['cx', 'cy', 'rx', 'ry']));
  reflect('SVGLineElement', lengths(['x1', 'y1', 'x2', 'y2']));
  for (const i of ['SVGPolylineElement', 'SVGPolygonElement']) reflect(i, { points: ['points', 'points', false], animatedPoints: ['points', 'points', true] });
  reflect('SVGTextContentElement', {
    textLength: ['length', 'textLength', '0'],
    lengthAdjust: ['enum', 'lengthAdjust', ['spacing', 'spacingAndGlyphs'], 1],
  });
  reflect('SVGTextPositioningElement', {
    x: ['lengths', 'x'], y: ['lengths', 'y'], dx: ['lengths', 'dx'], dy: ['lengths', 'dy'], rotate: ['numbers', 'rotate'],
  });
  reflect('SVGTextPathElement', {
    startOffset: ['length', 'startOffset', '0'],
    method: ['enum', 'method', ['align', 'stretch'], 1],
    spacing: ['enum', 'spacing', ['auto', 'exact'], 2],
    side: ['enum', 'side', ['left', 'right'], 1],
  });
  const UNIT = ['userSpaceOnUse', 'objectBoundingBox'];
  reflect('SVGGradientElement', {
    gradientUnits: ['enum', 'gradientUnits', UNIT, 2], gradientTransform: ['transforms', 'gradientTransform'],
    spreadMethod: ['enum', 'spreadMethod', ['pad', 'reflect', 'repeat'], 1],
  });
  reflect('SVGLinearGradientElement', { ...lengths(['x1', 'y1', 'y2'], '0%'), ...lengths(['x2'], '100%') });
  const center = (attr) => (el) => { const s = el.getAttribute(attr); return (s === null ? null : parseLength(s)) || parseLength('50%'); };
  reflect('SVGRadialGradientElement', {
    ...lengths(['cx', 'cy', 'r'], '50%'), fx: ['length', 'fx', center('cx')], fy: ['length', 'fy', center('cy')],
    ...lengths(['fr'], '0%'),
  });
  reflect('SVGStopElement', { offset: ['fraction', 'offset'] });
  reflect('SVGPatternElement', {
    patternUnits: ['enum', 'patternUnits', UNIT, 2], patternContentUnits: ['enum', 'patternContentUnits', UNIT, 1],
    patternTransform: ['transforms', 'patternTransform'],
  });
  reflect('SVGClipPathElement', { clipPathUnits: ['enum', 'clipPathUnits', UNIT, 1], transform: ['transforms', 'transform'] });
  reflect('SVGMaskElement', { maskUnits: ['enum', 'maskUnits', UNIT, 2], maskContentUnits: ['enum', 'maskContentUnits', UNIT, 1] });
  // `orient`: auto, an angle or auto-start-reverse.
  const orientType = (el) => {
    const v = (el.getAttribute('orient') ?? '').trim();
    return v === 'auto' ? 1 : v === 'auto-start-reverse' ? 3 : 2;
  };
  reflect('SVGMarkerElement', {
    ...lengths(['refX', 'refY']), ...lengths(['markerWidth', 'markerHeight'], '3'),
    markerUnits: ['enum', 'markerUnits', ['userSpaceOnUse', 'strokeWidth'], 2],
  });
  members('SVGMarkerElement', {
    get orientType() {
      return per(on(this, 'SVGMarkerElement'), 'orientType', () => new SVGAnimatedEnumeration(TOKEN, {
        get: () => orientType(this),
        set: (v) => {
          v &= 0xffff;
          if (!(v >= 1 && v <= 3)) throw new TypeError('The enumeration value provided is out of range.');
          this.setAttribute('orient', v === 1 ? 'auto' : v === 3 ? 'auto-start-reverse' : '0');
        },
      }));
    },
    get orientAngle() {
      return per(on(this, 'SVGMarkerElement'), 'orientAngle', () => new SVGAnimatedAngle(TOKEN, (ro) =>
        new SVGAngle(TOKEN, new Reflected(this, 'orient', ro, (s) => (s === null ? null : parseAngle(s)) || ANGLE_ZERO, printLength))));
    },
    get orient() { return on(this, 'SVGMarkerElement').getAttribute('orient') ?? ''; },
    set orient(v) { on(this, 'SVGMarkerElement').setAttribute('orient', String(v)); },
    setOrientToAuto() { on(this, 'SVGMarkerElement').setAttribute('orient', 'auto'); },
    setOrientToAngle(angle) {
      on(this, 'SVGMarkerElement');
      need(arguments, 1, 'setOrientToAngle');
      const r = angle !== null && typeof angle === 'object' ? angleRecord(angle) : null;
      if (!r) throw new TypeError("The provided value is not of type 'SVGAngle'.");
      this.setAttribute('orient', printLength(r.read()));
    },
  });
  const plain = (iface, names) => {
    for (const name of names) {
      def(G[iface].prototype, name, {
        get() { return on(this, iface).getAttribute(name) ?? ''; },
        set(v) { on(this, iface).setAttribute(name, String(v)); },
      });
    }
  };
  reflect('SVGAElement', { target: ['string', 'target'] });
  plain('SVGAElement', ['download', 'ping', 'rel']);
  members('SVGAElement', {
    get relList() { return N.relList(on(this, 'SVGAElement')); },
    set relList(v) { this.relList.value = v; },
  });
  plain('SVGScriptElement', ['type']);
  members('SVGScriptElement', {
    get async() { return on(this, 'SVGScriptElement').hasAttribute('async'); },
    set async(v) { on(this, 'SVGScriptElement').toggleAttribute('async', !!v); },
  });
  plain('SVGStyleElement', ['type', 'media', 'title']);
  members('SVGStyleElement', {
    get disabled() { const { sheet } = on(this, 'SVGStyleElement'); return !!sheet && sheet.disabled; },
    set disabled(v) { const { sheet } = on(this, 'SVGStyleElement'); if (sheet) sheet.disabled = !!v; },
  });

  // ------------------------------------------------------------ filters
  // https://drafts.fxtf.org/filter-effects/#DOMInterfaces
  reflect('SVGFilterElement', { filterUnits: ['enum', 'filterUnits', UNIT, 2], primitiveUnits: ['enum', 'primitiveUnits', UNIT, 1] });
  const PRIMITIVES = ['Blend', 'ColorMatrix', 'ComponentTransfer', 'Composite', 'ConvolveMatrix',
    'DiffuseLighting', 'DisplacementMap', 'DropShadow', 'Flood', 'GaussianBlur', 'Image', 'Merge',
    'Morphology', 'Offset', 'SpecularLighting', 'Tile', 'Turbulence'];
  for (const p of PRIMITIVES) {
    reflect(`SVGFE${p}Element`, { ...lengths(['x', 'y'], '0%'), ...lengths(['width', 'height'], '100%'), result: ['string', 'result'] });
  }
  for (const p of ['Blend', 'ColorMatrix', 'ComponentTransfer', 'Composite', 'ConvolveMatrix',
    'DiffuseLighting', 'DisplacementMap', 'DropShadow', 'GaussianBlur', 'MergeNode', 'Morphology',
    'Offset', 'SpecularLighting', 'Tile']) reflect(`SVGFE${p}Element`, { in1: ['string', 'in'] });
  for (const p of ['Blend', 'Composite', 'DisplacementMap']) reflect(`SVGFE${p}Element`, { in2: ['string', 'in2'] });
  const num = (names, dflt = 0) => Object.fromEntries(names.map((n) => [n, ['number', n, dflt]]));
  const both = (prefix, attr, dflt, kind = 'number') => ({ [`${prefix}X`]: [kind, attr, dflt, 0], [`${prefix}Y`]: [kind, attr, dflt, 1] });
  const EDGE = ['duplicate', 'wrap', 'none'];
  const CHANNEL = ['R', 'G', 'B', 'A'];
  reflect('SVGFEBlendElement', {
    mode: ['enum', 'mode', ['normal', 'multiply', 'screen', 'darken', 'lighten', 'overlay', 'color-dodge', 'color-burn',
      'hard-light', 'soft-light', 'difference', 'exclusion', 'hue', 'saturation', 'color', 'luminosity'], 1],
  });
  reflect('SVGFEColorMatrixElement', {
    type: ['enum', 'type', ['matrix', 'saturate', 'hueRotate', 'luminanceToAlpha'], 1], values: ['numbers', 'values'],
  });
  reflect('SVGComponentTransferFunctionElement', {
    type: ['enum', 'type', ['identity', 'table', 'discrete', 'linear', 'gamma'], 1], tableValues: ['numbers', 'tableValues'],
    ...num(['slope'], 1), ...num(['intercept']), ...num(['amplitude', 'exponent'], 1), ...num(['offset']),
  });
  reflect('SVGFECompositeElement', {
    operator: ['enum', 'operator', ['over', 'in', 'out', 'atop', 'xor', 'arithmetic', 'lighter'], 1], ...num(['k1', 'k2', 'k3', 'k4']),
  });
  reflect('SVGFEConvolveMatrixElement', {
    ...both('order', 'order', 3, 'integer'), kernelMatrix: ['numbers', 'kernelMatrix'], ...num(['divisor'], 1), ...num(['bias']),
    targetX: ['integer', 'targetX', 0], targetY: ['integer', 'targetY', 0], edgeMode: ['enum', 'edgeMode', EDGE, 1],
    ...both('kernelUnitLength', 'kernelUnitLength', 0), preserveAlpha: ['boolean', 'preserveAlpha'],
  });
  reflect('SVGFEDiffuseLightingElement', { ...num(['surfaceScale', 'diffuseConstant'], 1), ...both('kernelUnitLength', 'kernelUnitLength', 0) });
  reflect('SVGFESpecularLightingElement', {
    ...num(['surfaceScale', 'specularConstant', 'specularExponent'], 1), ...both('kernelUnitLength', 'kernelUnitLength', 0),
  });
  reflect('SVGFEDisplacementMapElement', {
    ...num(['scale']), xChannelSelector: ['enum', 'xChannelSelector', CHANNEL, 4], yChannelSelector: ['enum', 'yChannelSelector', CHANNEL, 4],
  });
  reflect('SVGFEDistantLightElement', num(['azimuth', 'elevation']));
  reflect('SVGFEPointLightElement', num(['x', 'y', 'z']));
  reflect('SVGFESpotLightElement', {
    ...num(['x', 'y', 'z', 'pointsAtX', 'pointsAtY', 'pointsAtZ', 'limitingConeAngle']), ...num(['specularExponent'], 1),
  });
  reflect('SVGFEGaussianBlurElement', { ...both('stdDeviation', 'stdDeviation', 0), edgeMode: ['enum', 'edgeMode', EDGE, 3] });
  reflect('SVGFEDropShadowElement', { ...num(['dx', 'dy'], 2), ...both('stdDeviation', 'stdDeviation', 2) });
  for (const i of ['SVGFEGaussianBlurElement', 'SVGFEDropShadowElement']) {
    members(i, {
      setStdDeviation(stdDeviationX, stdDeviationY) {
        on(this, i);
        need(arguments, 2, 'setStdDeviation');
        this.setAttribute('stdDeviation', `${text(float(stdDeviationX))} ${text(float(stdDeviationY))}`);
      },
    });
  }
  reflect('SVGFEImageElement', { crossOrigin: ['string', 'crossorigin'] });
  reflect('SVGFEMorphologyElement', { operator: ['enum', 'operator', ['erode', 'dilate'], 1], ...both('radius', 'radius', 0) });
  reflect('SVGFEOffsetElement', num(['dx', 'dy']));
  reflect('SVGFETurbulenceElement', {
    ...both('baseFrequency', 'baseFrequency', 0), numOctaves: ['integer', 'numOctaves', 1], ...num(['seed']),
    stitchTiles: ['enum', 'stitchTiles', ['stitch', 'noStitch'], 2], type: ['enum', 'type', ['fractalNoise', 'turbulence'], 2],
  });

  // ------------------------------------------------------------ geometry
  // `N.svgGeometry(el, what)` answers from the renderer: the bounding box
  // (0), the matrix to the nearest viewport (1) or to the document (2),
  // or the characters of text (3).
  const matrix = (m) => new DOMMatrix(m);
  // Without rendering: the transforms up to the nearest viewport element.
  const unrendered = (el) => {
    const vp = viewportOf(el);
    if (!vp && N.isElement(el, 'SVGSVGElement')) return null;
    let m = [1, 0, 0, 1, 0, 0];
    for (let e = el; e && e !== vp; e = e.parentNode) {
      if (N.isElement(e, 'SVGGraphicsElement')) {
        for (const t of parseTransforms(e.getAttribute('transform') ?? '').reverse()) m = times(t.m, m);
      }
    }
    return m;
  };
  members('SVGGraphicsElement', {
    getBBox() {
      const b = N.svgGeometry(on(this, 'SVGGraphicsElement'), 0) || [0, 0, 0, 0];
      return new DOMRect(b[0], b[1], b[2], b[3]);
    },
    getCTM() {
      const m = N.svgGeometry(on(this, 'SVGGraphicsElement'), 1) || unrendered(this);
      return m && matrix(m);
    },
    getScreenCTM() {
      const m = N.svgGeometry(on(this, 'SVGGraphicsElement'), 2);
      if (!m) { const local = unrendered(this); return local && matrix(local); }
      const s = N.scroll();
      return matrix([m[0], m[1], m[2], m[3], m[4] - s[0], m[5] - s[1]]);
    },
  });

  // Path data equivalent to a shape in its user space (the geometry
  // properties, else the attributes).
  const pathOf = (el) => {
    const cs = styleOf(el);
    const number = (name) => {
      const v = cs ? cs.getPropertyValue(name) : '';
      return /^-?[\d.]+(e[+-]?\d+)?px$/i.test(v) ? parseFloat(v) : el[name].baseVal.value;
    };
    // `rx`/`ry`: one alone gives both.
    const radii = () => {
      const auto = (n) => !/\d/.test((cs && cs.getPropertyValue(n)) || el.getAttribute(n) || '');
      const ax = auto('rx'), ay = auto('ry');
      const rx = ax ? (ay ? 0 : number('ry')) : number('rx');
      return [max(0, rx), max(0, ay ? rx : number('ry'))];
    };
    const oval = (cx, cy, rx, ry) => (rx > 0 && ry > 0
      ? `M${cx + rx} ${cy}A${rx} ${ry} 0 0 1 ${cx} ${cy + ry}A${rx} ${ry} 0 0 1 ${cx - rx} ${cy}A${rx} ${ry} 0 0 1 ${cx} ${cy - ry}A${rx} ${ry} 0 0 1 ${cx + rx} ${cy}Z` : '');
    switch (el.localName) {
      case 'path': {
        const m = cs && /^path\(\s*(["'])(.*)\1\s*\)$/.exec(cs.getPropertyValue('d'));
        return m ? m[2] : el.getAttribute('d') || '';
      }
      case 'rect': {
        const x = number('x'), y = number('y'), w = number('width'), h = number('height');
        if (!(w > 0 && h > 0)) return '';
        let [rx, ry] = radii();
        rx = min(rx, w / 2);
        ry = min(ry, h / 2);
        if (!(rx > 0 && ry > 0)) return `M${x} ${y}H${x + w}V${y + h}H${x}Z`;
        const arc = (px, py) => `A${rx} ${ry} 0 0 1 ${px} ${py}`;
        return `M${x + rx} ${y}H${x + w - rx}${arc(x + w, y + ry)}V${y + h - ry}${arc(x + w - rx, y + h)}H${x + rx}${arc(x, y + h - ry)}V${y + ry}${arc(x + rx, y)}Z`;
      }
      case 'circle': { const r = number('r'); return oval(number('cx'), number('cy'), r, r); }
      case 'ellipse': return oval(number('cx'), number('cy'), ...radii());
      case 'line': return `M${number('x1')} ${number('y1')}L${number('x2')} ${number('y2')}`;
      case 'polyline': case 'polygon': {
        const list = parsePoints(el.getAttribute('points') ?? '');
        return list.length ? `M${list.flat().join(' ')}${el.localName === 'polygon' ? 'Z' : ''}` : '';
      }
      default: return '';
    }
  };
  let hits = null;
  const hit = (el, point, test) => {
    const [x, y] = geo.pointInit(point);
    const d = pathOf(el);
    if (!d || !Number.isFinite(x) || !Number.isFinite(y)) return false;
    if (!hits) hits = document.createElementNS('http://www.w3.org/1999/xhtml', 'canvas').getContext('2d');
    return !!hits && test(hits, new Path2D(d), x, y, getComputedStyle(el), d);
  };
  members('SVGGeometryElement', {
    isPointInFill(point = {}) {
      return hit(on(this, 'SVGGeometryElement'), point, (c, path, x, y, cs) =>
        c.isPointInPath(path, x, y, cs.getPropertyValue('fill-rule') === 'evenodd' ? 'evenodd' : 'nonzero'));
    },
    isPointInStroke(point = {}) {
      const el = on(this, 'SVGGeometryElement');
      return hit(el, point, (c, path, x, y, cs, d) => {
        const w = parseFloat(cs.getPropertyValue('stroke-width'));
        if (w === 0) return false;
        // Percentages are of the viewport's diagonal.
        const px = (s) => (/%$/.test(s) ? parseFloat(s) * basis(el, 'r') / 100 : parseFloat(s));
        c.lineWidth = Number.isFinite(w) ? w : 1;
        c.lineCap = cs.getPropertyValue('stroke-linecap') || 'butt';
        c.lineJoin = cs.getPropertyValue('stroke-linejoin') || 'miter';
        c.miterLimit = parseFloat(cs.getPropertyValue('stroke-miterlimit')) || 4;
        const dashes = words(cs.getPropertyValue('stroke-dasharray') || 'none').map(px);
        const dashed = dashes.length > 0 && dashes.every((v) => v >= 0) && dashes.some((v) => v > 0);
        const authored = el.pathLength.baseVal;
        const scale = dashed && authored > 0 ? N.svgPath(d, 0, 0) / authored : 1;
        c.setLineDash(dashed ? dashes.map((v) => v * scale) : []);
        c.lineDashOffset = dashed ? (px(cs.getPropertyValue('stroke-dashoffset')) || 0) * scale : 0;
        if (cs.getPropertyValue('vector-effect') === 'non-scaling-stroke') {
          // The stroke is made in the coordinate system of the screen.
          const m = N.svgGeometry(el, 2);
          if (m) {
            const there = new Path2D();
            there.addPath(path, matrix(m));
            return c.isPointInStroke(there, ...at(m, x, y));
          }
        }
        return c.isPointInStroke(path, x, y);
      });
    },
    getTotalLength() { return N.svgPath(pathOf(on(this, 'SVGGeometryElement')), 0, 0); },
    getPointAtLength(distance) {
      on(this, 'SVGGeometryElement');
      need(arguments, 1, 'getPointAtLength');
      const along = float(distance);
      const d = pathOf(this);
      const x = N.svgPath(d, along, 1);
      if (x === null) throw new DOMException("Failed to execute 'getPointAtLength' on 'SVGGeometryElement': The element's path is empty.", 'InvalidStateError');
      return new DOMPoint(x, N.svgPath(d, along, 2));
    },
  });

  // ------------------------------------------------------------ text
  // https://svgwg.org/svg2-draft/text.html#InterfaceSVGTextContentElement
  // The characters of an element: [length, then per UTF-16 code unit the
  // start x, y, the end x, y, the width of the glyph cell, its top from
  // the start, its height, its rotation].
  const chars = (el) => N.svgGeometry(on(el, 'SVGTextContentElement'), 3) || [0];
  const count = (c) => (c.length - 1) / 9;
  // Without the others: how many there are, and one of them.
  const countOf = (el) => N.svgGeometry(on(el, 'SVGTextContentElement'), 6) || 0;
  const charOf = (el, i, what) => {
    i >>>= 0;
    return N.svgGeometry(on(el, 'SVGTextContentElement'), 8, i) || outside(i, countOf(el), what);
  };
  const outside = (i, n, what) => {
    throw new DOMException(`Failed to execute '${what}' on 'SVGTextContentElement': The charnum provided (${i}) is greater than or equal to the maximum bound (${n}).`, 'IndexSizeError');
  };
  const char = (c, i, what) => {
    i >>>= 0;
    if (i >= count(c)) outside(i, count(c), what);
    return c.slice(1 + i * 9, 10 + i * 9);
  };
  // The [text node, offset] of each character: those of the text nodes
  // without the white space that is collapsed away.
  const unitsOf = (el) => {
    const units = [];
    const walk = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    const keep = /^(pre|break-spaces|preserve)/.test(getComputedStyle(el).whiteSpace);
    let space = true;
    for (let t; (t = walk.nextNode());) {
      for (let i = 0; i < t.length; i++) {
        const white = /[ \t\n\r]/.test(t.data[i]);
        if (keep || !white || !space) units.push([t, i]);
        space = white;
      }
    }
    return units;
  };
  // The boxes [x, y, width, height] in the document of the text of
  // `range` in SVG text, one per text node or rotated character
  // (editing.js: `Range.getClientRects()`).
  N.shared.svgRangeRects = (range) => {
    const { commonAncestorContainer: root } = range;
    const inside = (root.nodeType === 1 ? root : root.parentElement);
    const own = inside && inside.closest('text');
    const texts = own ? [own] : inside ? [...inside.querySelectorAll('text')] : [];
    const out = [];
    for (const el of texts) {
      if (!N.isElement(el, 'SVGTextElement') || !range.intersectsNode(el)) continue;
      const c = chars(el), m = N.svgGeometry(el, 2);
      const boxes = [];
      unitsOf(el).forEach(([node, i], k) => {
        if (k >= count(c) || !range.intersectsNode(node)) return;
        if (node === range.startContainer && i < range.startOffset || node === range.endContainer && i >= range.endOffset) return;
        const [x, y, , , w, top, h, angle] = c.slice(1 + k * 9, 10 + k * 9);
        const last = boxes[boxes.length - 1];
        if (angle === 0 && last && last.node === node && last.angle === 0 && last.y === y + top) {
          const right = max(last.x + last.w, x + w);
          last.x = min(last.x, x);
          last.w = right - last.x;
        } else boxes.push({ node, angle, x, y: y + top, w, h, at: [x, y] });
      });
      for (const b of boxes) {
        const to = m ? times(m, b.angle === 0 ? [1, 0, 0, 1, 0, 0] : T.rotate(b.angle, ...b.at).m) : null;
        if (!to) continue;
        const p = [[b.x, b.y], [b.x + b.w, b.y], [b.x, b.y + b.h], [b.x + b.w, b.y + b.h]].map((q) => at(to, q[0], q[1]));
        const xs = p.map((q) => q[0]), ys = p.map((q) => q[1]);
        out.push([min(...xs), min(...ys), max(...xs) - min(...xs), max(...ys) - min(...ys)]);
      }
    }
    return out;
  };
  members('SVGTextContentElement', {
    getNumberOfChars() { return countOf(this); },
    getComputedTextLength() { return N.svgGeometry(on(this, 'SVGTextContentElement'), 7) || 0; },
    getSubStringLength(charnum, nchars) {
      const el = on(this, 'SVGTextContentElement');
      need(arguments, 2, 'getSubStringLength');
      charnum >>>= 0;
      const n = countOf(el);
      if (charnum >= n) outside(charnum, n, 'getSubStringLength');
      return N.svgGeometry(el, 9, charnum, min(n, charnum + (nchars >>> 0)));
    },
    getStartPositionOfChar(charnum) {
      on(this, 'SVGTextContentElement');
      need(arguments, 1, 'getStartPositionOfChar');
      const c = charOf(this, charnum, 'getStartPositionOfChar');
      return new DOMPoint(c[0], c[1]);
    },
    getEndPositionOfChar(charnum) {
      on(this, 'SVGTextContentElement');
      need(arguments, 1, 'getEndPositionOfChar');
      const c = charOf(this, charnum, 'getEndPositionOfChar');
      return new DOMPoint(c[2], c[3]);
    },
    getExtentOfChar(charnum) {
      on(this, 'SVGTextContentElement');
      need(arguments, 1, 'getExtentOfChar');
      const [x, y, , , w, top, h, angle] = charOf(this, charnum, 'getExtentOfChar');
      if (angle === 0) return new DOMRect(x, y + top, w, h);
      // The box around the rotated glyph cell.
      const { m } = T.rotate(angle, x, y);
      const corners = [[x, y + top], [x + w, y + top], [x, y + top + h], [x + w, y + top + h]].map((p) => at(m, p[0], p[1]));
      const xs = corners.map((p) => p[0]), ys = corners.map((p) => p[1]);
      const left = min(...xs), up = min(...ys);
      return new DOMRect(left, up, max(...xs) - left, max(...ys) - up);
    },
    getRotationOfChar(charnum) {
      on(this, 'SVGTextContentElement');
      need(arguments, 1, 'getRotationOfChar');
      return charOf(this, charnum, 'getRotationOfChar')[7];
    },
    getCharNumAtPosition(point = {}) {
      const c = chars(this);
      const [px, py] = geo.pointInit(point);
      // The last one drawn there.
      for (let i = count(c) - 1; i >= 0; i--) {
        const [x, y, , , w, top, h, angle] = c.slice(1 + i * 9, 10 + i * 9);
        if (w <= 0) continue;
        const p = angle === 0 ? [px, py] : at(T.rotate(-angle, x, y).m, px, py);
        if (p[0] >= x && p[0] <= x + w && p[1] >= y + top && p[1] <= y + top + h) return i;
      }
      return -1;
    },
    selectSubString(charnum, nchars) {
      const el = on(this, 'SVGTextContentElement');
      need(arguments, 2, 'selectSubString');
      const c = chars(el);
      char(c, charnum, 'selectSubString');
      charnum >>>= 0;
      const end = min(count(c), charnum + (nchars >>> 0));
      // The text nodes without the white space that is collapsed away.
      const units = unitsOf(el);
      const from = units[charnum], to = units[end - 1];
      const selection = getSelection();
      if (from && end === charnum) selection.collapse(from[0], from[1]);
      else if (from && to) selection.setBaseAndExtent(from[0], from[1], to[0], to[1] + 1);
    },
  });

  // ------------------------------------------------------------ SVGSVGElement
  // The elements that draw something themselves.
  const DRAWN = 'path, rect, circle, ellipse, line, polyline, polygon, text, image, use';
  // The box of `el` in the user space of the viewport element `svg`.
  const boxIn = (svg, el) => {
    const b = N.svgGeometry(el, 4), m = N.svgGeometry(el, 2), root = N.svgGeometry(svg, 2);
    const back = root && inverse(root);
    if (!b || !m || !back) return null;
    const to = times(back, m);
    const corners = [at(to, b[0], b[1]), at(to, b[0] + b[2], b[1]), at(to, b[0], b[1] + b[3]), at(to, b[0] + b[2], b[1] + b[3])];
    const xs = corners.map((p) => p[0]), ys = corners.map((p) => p[1]);
    return [min(...xs), min(...ys), max(...xs), max(...ys)];
  };
  const drawn = (el) => el.matches(DRAWN) && getComputedStyle(el).pointerEvents !== 'none';
  const intersects = (b, r) => b[0] < r[2] && b[2] > r[0] && b[1] < r[3] && b[3] > r[1];
  const encloses = (b, r) => b[0] >= r[0] && b[1] >= r[1] && b[2] <= r[2] && b[3] <= r[3];
  const rectangle = (r) => {
    if (!(r instanceof DOMRectReadOnly)) throw new TypeError("The provided value is not of type 'SVGRect'.");
    return [r.left, r.top, r.right, r.bottom];
  };
  const check = (svg, el, rect, test) => {
    if (!N.isElement(el, 'SVGElement')) throw new TypeError("The provided value is not of type 'SVGElement'.");
    const r = rectangle(rect);
    const b = svg.contains(el) && drawn(el) ? boxIn(svg, el) : null;
    return !!b && test(b, r);
  };
  const collect = (svg, rect, reference, test) => {
    const r = rectangle(rect);
    if (reference !== null && reference !== undefined && !N.isElement(reference, 'SVGElement')) {
      throw new TypeError("The provided value is not of type 'SVGElement'.");
    }
    const found = [...svg.querySelectorAll(DRAWN)].filter((el) => {
      if (reference && !reference.contains(el) || !drawn(el)) return false;
      const b = boxIn(svg, el);
      return !!b && test(b, r);
    });
    return N.nodeList(found);
  };
  // The timeline of the document fragment (SVG Animations §2.4), in
  // seconds; nothing follows it here.
  const timeline = (svg) => {
    let outer = svg;
    for (let p; (p = viewportOf(outer));) outer = p;
    return per(outer, 'timeline', () => ({ offset: 0, paused: null }));
  };
  const now = () => performance.now() / 1000;
  const S = 'SVGSVGElement';
  members(S, {
    getIntersectionList(rect, referenceElement) {
      on(this, S); need(arguments, 2, 'getIntersectionList');
      return collect(this, rect, referenceElement, intersects);
    },
    getEnclosureList(rect, referenceElement) {
      on(this, S); need(arguments, 2, 'getEnclosureList');
      return collect(this, rect, referenceElement, encloses);
    },
    checkIntersection(element, rect) { on(this, S); need(arguments, 2, 'checkIntersection'); return check(this, element, rect, intersects); },
    checkEnclosure(element, rect) { on(this, S); need(arguments, 2, 'checkEnclosure'); return check(this, element, rect, encloses); },
    deselectAll() { on(this, S); getSelection().removeAllRanges(); },
    createSVGNumber() { on(this, S); return new SVGNumber(TOKEN, new Free(0)); },
    createSVGLength() { on(this, S); return new SVGLength(TOKEN, new Free([0, 1, ''])); },
    createSVGAngle() { on(this, S); return new SVGAngle(TOKEN, new Free([0, 1, ''])); },
    createSVGPoint() { on(this, S); return new DOMPoint(); },
    createSVGMatrix() { on(this, S); return new DOMMatrix(); },
    createSVGRect() { on(this, S); return new DOMRect(); },
    createSVGTransform() { on(this, S); return newTransform(T.matrix([1, 0, 0, 1, 0, 0])); },
    createSVGTransformFromMatrix(matrix = {}) { on(this, S); return newTransform(T.matrix(geo.matrix2d(matrix))); },
    getElementById(elementId) {
      on(this, S); need(arguments, 1, 'getElementById');
      elementId = String(elementId);
      return elementId === '' ? null : this.querySelector(`#${CSS.escape(elementId)}`);
    },
    // Deprecated, without effect as specified.
    suspendRedraw(maxWaitMilliseconds) { on(this, S); need(arguments, 1, 'suspendRedraw'); return 1; },
    unsuspendRedraw(suspendHandleID) { on(this, S); need(arguments, 1, 'unsuspendRedraw'); },
    unsuspendRedrawAll() { on(this, S); },
    forceRedraw() { on(this, S); },
    pauseAnimations() { const t = timeline(on(this, S)); if (t.paused === null) t.paused = now(); },
    unpauseAnimations() {
      const t = timeline(on(this, S));
      if (t.paused !== null) { t.offset -= now() - t.paused; t.paused = null; }
    },
    animationsPaused() { return timeline(on(this, S)).paused !== null; },
    getCurrentTime() { const t = timeline(on(this, S)); return fround((t.paused ?? now()) + t.offset); },
    setCurrentTime(seconds) {
      on(this, S); need(arguments, 1, 'setCurrentTime');
      const t = timeline(this);
      t.offset = float(seconds) - (t.paused ?? now());
    },
  });
  def(Document.prototype, 'rootElement', {
    get() { const e = this.documentElement; return e && N.isElement(e, S) ? e : null; },
    set: undefined,
  });

  for (const [name, C] of Object.entries({
    SVGLength, SVGAngle, SVGNumber, SVGTransform, SVGPreserveAspectRatio, SVGUnitTypes, ...LISTS,
    SVGAnimatedString, SVGAnimatedEnumeration, SVGAnimatedNumber, SVGAnimatedInteger, SVGAnimatedBoolean,
    SVGAnimatedLength, SVGAnimatedAngle, SVGAnimatedRect, SVGAnimatedPreserveAspectRatio,
    SVGAnimatedNumberList, SVGAnimatedLengthList, SVGAnimatedTransformList,
  })) global(name, C);
})
