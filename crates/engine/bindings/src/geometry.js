// Geometry Interfaces Module Level 1 (https://drafts.csswg.org/geometry-1/):
// DOMPoint, DOMMatrix and DOMQuad, loaded on first use (workers/lazy.rs,
// `Lazy::Geometry`). DOMRect is in prelude.js: layout answers with it.
//
// Instances keep their state in private fields, so a getter or method of
// another object throws a TypeError as Web IDL asks. `N.shared.geometry`
// is what the other preludes use: the structured-clone steps, and the
// "live" points and matrices of the SVG DOM, which write their attribute
// when script changes them.
(function (N) {
  'use strict';
  const G = globalThis;
  const S = N.shared;
  const inWindow = !!G.document;
  const { sin, cos, tan, atan2, sqrt, min, max, PI } = Math;
  const need = (args, n, what) => {
    if (args.length < n) throw new TypeError(`Failed to execute ${what}: ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
  };
  // A dictionary argument (undefined and null are the empty one).
  const dict = (v, name) => {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') throw new TypeError(`The provided value is not of type '${name}'.`);
    return v;
  };
  const num = (v, dflt) => (v === undefined ? dflt : +v);
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });

  // ------------------------------------------------------------ points
  // Reads the members of a DOMPointInit in the order of Web IDL.
  const pointInit = (o) => {
    o = dict(o, 'DOMPointInit');
    const w = num(o.w, 1), x = num(o.x, 0), y = num(o.y, 0), z = num(o.z, 0);
    return [x, y, z, w];
  };
  let coords; // The [x, y, z, w] of a point.
  // Makes a point live: `live.read(c)` brings its [x, y, z, w] up to date,
  // `live.write(c, i, v)` takes a change of coordinate `i`.
  let setLive;
  let isPoint;
  class DOMPointReadOnly {
    #v;
    #live = null;
    constructor(x = 0, y = 0, z = 0, w = 1) { this.#v = [+x, +y, +z, +w]; }
    static {
      coords = (p) => { const c = p.#v; if (p.#live) p.#live.read(c); return c; };
      setLive = (p, live) => { p.#live = live; };
      isPoint = (p) => #v in p;
      S.setCoord = (p, i, v) => {
        const c = p.#v; // (Throws for another object, before the conversion.)
        v = +v;
        const live = p.#live;
        if (live) live.write(c, i, v); else c[i] = v;
      };
    }
    static fromPoint(other = {}) { return new DOMPointReadOnly(...pointInit(other)); }
    get x() { return coords(this)[0]; }
    get y() { return coords(this)[1]; }
    get z() { return coords(this)[2]; }
    get w() { return coords(this)[3]; }
    matrixTransform(matrix = {}) {
      const p = coords(this);
      return transform(matrixInit(matrix), p);
    }
    toJSON() { const [x, y, z, w] = coords(this); return { x, y, z, w }; }
  }
  const setCoord = S.setCoord;
  delete S.setCoord;
  let isWritablePoint;
  class DOMPoint extends DOMPointReadOnly {
    #writable;
    static { isWritablePoint = (p) => #writable in p; }
    constructor(x = 0, y = 0, z = 0, w = 1) { super(x, y, z, w); }
    static fromPoint(other = {}) { return new DOMPoint(...pointInit(other)); }
    get x() { return coords(this)[0]; } set x(v) { setCoord(this, 0, v); }
    get y() { return coords(this)[1]; } set y(v) { setCoord(this, 1, v); }
    get z() { return coords(this)[2]; } set z(v) { setCoord(this, 2, v); }
    get w() { return coords(this)[3]; } set w(v) { setCoord(this, 3, v); }
  }

  // ------------------------------------------------------------ matrices
  // A matrix is its 16 elements m11, m12, … m44 (column by column), and
  // whether it is 2D.
  const IDENTITY = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
  const m2d = (a, b, c, d, e, f) => [a, b, 0, 0, c, d, 0, 0, 0, 0, 1, 0, e, f, 0, 1];
  const NAMES = ['m11', 'm12', 'm13', 'm14', 'm21', 'm22', 'm23', 'm24', 'm31', 'm32', 'm33', 'm34', 'm41', 'm42', 'm43', 'm44'];
  const ALIASES = [['a', 'm11', 0, 1], ['b', 'm12', 1, 0], ['c', 'm21', 4, 0], ['d', 'm22', 5, 1], ['e', 'm41', 12, 0], ['f', 'm42', 13, 0]];
  const THIRD = [2, 3, 6, 7, 8, 9, 10, 11, 14, 15]; // The elements of a 3D matrix only.
  const same = (a, b) => a === b || (a !== a && b !== b);

  // a × b. Two 2D matrices are multiplied as such (an infinite element
  // must not make NaN of the others).
  const times = (a, b, flat) => {
    if (flat) {
      return m2d(a[0] * b[0] + a[4] * b[1], a[1] * b[0] + a[5] * b[1],
        a[0] * b[4] + a[4] * b[5], a[1] * b[4] + a[5] * b[5],
        a[0] * b[12] + a[4] * b[13] + a[12], a[1] * b[12] + a[5] * b[13] + a[13]);
    }
    const r = new Array(16);
    for (let c = 0; c < 16; c += 4) {
      for (let i = 0; i < 4; i++) {
        r[c + i] = a[i] * b[c] + a[4 + i] * b[c + 1] + a[8 + i] * b[c + 2] + a[12 + i] * b[c + 3];
      }
    }
    return r;
  };
  // "Validate and fixup (2D)" of a DOMMatrixInit: [elements, is2D].
  const fixup = (o, only2d) => {
    const v = {};
    const read = (k) => { const x = o[k]; if (x !== undefined) v[k] = +x; };
    for (const k of ['a', 'b', 'c', 'd', 'e', 'f', 'm11', 'm12', 'm21', 'm22', 'm41', 'm42']) read(k);
    let is2D;
    if (!only2d) {
      is2D = o.is2D;
      if (is2D !== undefined) is2D = !!is2D;
      for (const k of ['m13', 'm14', 'm23', 'm24', 'm31', 'm32', 'm33', 'm34', 'm43', 'm44']) read(k);
    }
    const m = IDENTITY.slice();
    for (const [alias, name, at] of ALIASES) {
      if (alias in v && name in v && !same(v[alias], v[name])) {
        throw new TypeError(`The '${alias}' property should equal the '${name}' property.`);
      }
      if (name in v) m[at] = v[name]; else if (alias in v) m[at] = v[alias];
    }
    let third = false;
    for (const i of THIRD) {
      const x = v[NAMES[i]];
      if (x === undefined) continue;
      m[i] = x;
      if (x !== IDENTITY[i]) third = true;
    }
    if (is2D && third) throw new TypeError('The is2D member is set to true but the input matrix is a 3d matrix.');
    return [m, is2D === undefined ? !third : is2D];
  };
  let elements, flat, assign, setElement, setLiveMatrix, isMatrix, make;
  // The [elements, is2D] of a DOMMatrixInit argument (of a matrix: its
  // own, unless script changed what reading its members gives).
  const matrixInit = (o) => {
    o = dict(o, 'DOMMatrixInit');
    return fixup(o, false);
  };

  const ABSOLUTE = { px: 1, cm: 96 / 2.54, mm: 96 / 25.4, q: 96 / 101.6, in: 96, pt: 4 / 3, pc: 16 };
  const ANGLE = { deg: 1, grad: 0.9, rad: 180 / PI, turn: 360 };
  // Parses a <transform-list> (or none, or nothing) with absolute lengths
  // only: [elements, is2D]. The style engine says whether it is valid and
  // evaluates the math functions; plain numbers are read here, as doubles.
  const parse = (text) => {
    const bad = () => new DOMException(`Failed to parse '${text}'.`, 'SyntaxError');
    if (text === '') return [IDENTITY.slice(), true];
    const list = N.parseTransform(text);
    if (list === null) throw bad();
    const css = text.replace(/\/\*[^]*?(?:\*\/|$)/g, ' ').toLowerCase();
    // No relative lengths, percentages or functions of the element.
    const dimensions = /(?:\d|\.\d|\d\.\d*)(?:e[+-]?\d+)?(%|[a-z]+)/g;
    for (let d; (d = dimensions.exec(css.replace(/[a-z][a-z0-9-]*\(/g, ' (')));) {
      if (!(d[1] in ABSOLUTE) && !(d[1] in ANGLE)) throw bad();
    }
    if (/\b(?:var|env|attr|sibling-index|sibling-count|random|if|inherit)\(/.test(css)) throw bad();
    let m = IDENTITY.slice();
    let is2D = true;
    // `name(arguments)`, where no argument is a function itself.
    const plain = css.match(/[a-z0-9]+\((?:[^()]|\([^()]*(?:\([^()]*(?:\([^()]*\)[^()]*)*\)[^()]*)*\))*\)/g) || [];
    list.forEach((fn, i) => {
      let a = fn.slice(1);
      const src = plain.length === list.length ? plain[i] : '(';
      const inner = src.slice(src.indexOf('(') + 1, -1);
      const values = /[(]/.test(inner) || src === '(' ? null : inner.split(',').map((s) => {
        const p = /^\s*([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)([a-z]*)\s*$/.exec(s);
        return p ? Number(p[1]) * (p[2] ? ABSOLUTE[p[2]] || ANGLE[p[2]] : 1) : null;
      });
      if (values && !values.includes(null)) a = exact(src.slice(0, src.indexOf('(')), values, a);
      const f = FUNCTIONS[fn[0]](a);
      m = times(m, f[0], is2D && f[1]);
      is2D = is2D && f[1];
    });
    return [m, is2D];
  };
  // The arguments of `name(v…)` in the form the engine lists them (`a`).
  const exact = (name, v, a) => {
    switch (name) {
      case 'matrix': case 'matrix3d': case 'translate3d': case 'scale3d': case 'rotate3d': case 'rotate': case 'rotatez': case 'perspective': return v;
      case 'translate': case 'skew': return [v[0], v[1] ?? 0, 0];
      case 'translatex': case 'skewx': return [v[0], 0, 0];
      case 'translatey': case 'skewy': return [0, v[0], 0];
      case 'translatez': return [0, 0, v[0]];
      case 'scale': return [v[0], v[1] ?? v[0], 1];
      case 'scalex': return [v[0], 1, 1];
      case 'scaley': return [1, v[0], 1];
      case 'scalez': return [1, 1, v[0]];
      case 'rotatex': return [1, 0, 0, v[0]];
      case 'rotatey': return [0, 1, 0, v[0]];
      default: return a;
    }
  };
  const FUNCTIONS = {
    matrix: (a) => [m2d(...a), true],
    matrix3d: (a) => [a.slice(), false],
    translate: (a) => [translation(a[0], a[1], a[2]), !a[2]],
    scale: (a) => [scaling(a[0], a[1], a[2]), a[2] === 1],
    rotate: (a) => [rotation(0, 0, 1, a[0]), true],
    rotate3d: (a) => [rotation(a[0], a[1], a[2], a[3]), a[0] === 0 && a[1] === 0],
    skew: (a) => [m2d(1, tan(a[1] * PI / 180), tan(a[0] * PI / 180), 1, 0, 0), true],
    perspective: (a) => {
      const m = IDENTITY.slice();
      if (a.length && Number.isFinite(a[0])) m[11] = -1 / max(a[0], 1);
      return [m, false];
    },
  };
  const translation = (x, y, z) => { const m = m2d(1, 0, 0, 1, x, y); m[14] = z; return m; };
  const scaling = (x, y, z) => { const m = m2d(x, 0, 0, y, 0, 0); m[10] = z; return m; };
  // The rotation by `deg` about the axis (x, y, z).
  const rotation = (x, y, z, deg) => {
    const l = sqrt(x * x + y * y + z * z);
    if (l === 0) return IDENTITY.slice();
    const a = deg * PI / 180;
    if (x === 0 && y === 0) {
      const s = z < 0 ? -sin(a) : sin(a), c = cos(a);
      return m2d(c, s, -s, c, 0, 0);
    }
    x /= l; y /= l; z /= l;
    const sc = sin(a / 2) * cos(a / 2), sq = sin(a / 2) ** 2;
    return [
      1 - 2 * (y * y + z * z) * sq, 2 * (x * y * sq + z * sc), 2 * (x * z * sq - y * sc), 0,
      2 * (x * y * sq - z * sc), 1 - 2 * (x * x + z * z) * sq, 2 * (y * z * sq + x * sc), 0,
      2 * (x * z * sq + y * sc), 2 * (y * z * sq - x * sc), 1 - 2 * (x * x + y * y) * sq, 0,
      0, 0, 0, 1,
    ];
  };
  // The inverse of [m, is2D]; one that has none is all NaN (and 3D).
  const invert = (m, is2D) => {
    const none = () => [new Array(16).fill(NaN), false];
    if (is2D) {
      const a = m[0], b = m[1], c = m[4], d = m[5], e = m[12], f = m[13];
      const det = a * d - b * c;
      if (!Number.isFinite(det) || det === 0) return none();
      return [m2d(d / det, -b / det, -c / det, a / det, (c * f - d * e) / det, (b * e - a * f) / det), true];
    }
    const s0 = m[0] * m[5] - m[4] * m[1], s1 = m[0] * m[6] - m[4] * m[2], s2 = m[0] * m[7] - m[4] * m[3];
    const s3 = m[1] * m[6] - m[5] * m[2], s4 = m[1] * m[7] - m[5] * m[3], s5 = m[2] * m[7] - m[6] * m[3];
    const c5 = m[10] * m[15] - m[14] * m[11], c4 = m[9] * m[15] - m[13] * m[11], c3 = m[9] * m[14] - m[13] * m[10];
    const c2 = m[8] * m[15] - m[12] * m[11], c1 = m[8] * m[14] - m[12] * m[10], c0 = m[8] * m[13] - m[12] * m[9];
    const det = s0 * c5 - s1 * c4 + s2 * c3 + s3 * c2 - s4 * c1 + s5 * c0;
    if (!Number.isFinite(det) || det === 0) return none();
    const r = [
      m[5] * c5 - m[6] * c4 + m[7] * c3, -m[1] * c5 + m[2] * c4 - m[3] * c3,
      m[13] * s5 - m[14] * s4 + m[15] * s3, -m[9] * s5 + m[10] * s4 - m[11] * s3,
      -m[4] * c5 + m[6] * c2 - m[7] * c1, m[0] * c5 - m[2] * c2 + m[3] * c1,
      -m[12] * s5 + m[14] * s2 - m[15] * s1, m[8] * s5 - m[10] * s2 + m[11] * s1,
      m[4] * c4 - m[5] * c2 + m[7] * c0, -m[0] * c4 + m[1] * c2 - m[3] * c0,
      m[12] * s4 - m[13] * s2 + m[15] * s0, -m[8] * s4 + m[9] * s2 - m[11] * s0,
      -m[4] * c3 + m[5] * c1 - m[6] * c0, m[0] * c3 - m[1] * c1 + m[2] * c0,
      -m[12] * s3 + m[13] * s1 - m[14] * s0, m[8] * s3 - m[9] * s1 + m[10] * s0,
    ];
    for (let i = 0; i < 16; i++) r[i] /= det;
    return [r, false];
  };
  const transform = ([m, is2D], [x, y, z, w]) => {
    if (is2D && z === 0 && w === 1) return new DOMPoint(m[0] * x + m[4] * y + m[12], m[1] * x + m[5] * y + m[13], 0, 1);
    return new DOMPoint(
      m[0] * x + m[4] * y + m[8] * z + m[12] * w, m[1] * x + m[5] * y + m[9] * z + m[13] * w,
      m[2] * x + m[6] * y + m[10] * z + m[14] * w, m[3] * x + m[7] * y + m[11] * z + m[15] * w);
  };
  // The operations: [elements, is2D] and arguments to [elements, is2D].
  const by = (m, is2D, n, nFlat) => [times(m, n, is2D && nFlat), is2D && nFlat];
  const OPS = {
    translate(m, f, x, y, z) {
      x = num(x, 0); y = num(y, 0); z = num(z, 0);
      return by(m, f, translation(x, y, z), z === 0);
    },
    scale(m, f, sx, sy, sz, ox, oy, oz) {
      sx = num(sx, 1); sy = num(sy, sx); sz = num(sz, 1); ox = num(ox, 0); oy = num(oy, 0); oz = num(oz, 0);
      let r = [m, f];
      if (ox !== 0 || oy !== 0 || oz !== 0) r = by(r[0], r[1], translation(ox, oy, oz), oz === 0);
      r = by(r[0], r[1], scaling(sx, sy, sz), sz === 1);
      if (ox !== 0 || oy !== 0 || oz !== 0) r = by(r[0], r[1], translation(-ox, -oy, -oz), oz === 0);
      return r;
    },
    scale3d(m, f, s, ox, oy, oz) { s = num(s, 1); return OPS.scale(m, f, s, s, s, ox, oy, oz); },
    rotate(m, f, rx, ry, rz) {
      const [y, z] = [ry, rz];
      rx = num(rx, 0); ry = num(ry, 0); rz = num(rz, 0);
      if (y === undefined && z === undefined) { rz = rx; rx = 0; }
      let r = [m, f];
      if (rz !== 0) r = by(r[0], r[1], rotation(0, 0, 1, rz), true);
      if (ry !== 0) r = by(r[0], r[1], rotation(0, 1, 0, ry), false);
      if (rx !== 0) r = by(r[0], r[1], rotation(1, 0, 0, rx), false);
      return r;
    },
    rotateFromVector(m, f, x, y) {
      x = num(x, 0); y = num(y, 0);
      return x === 0 && y === 0 ? [m, f] : by(m, f, rotation(0, 0, 1, atan2(y, x) * 180 / PI), true);
    },
    rotateAxisAngle(m, f, x, y, z, angle) {
      x = num(x, 0); y = num(y, 0); z = num(z, 0); angle = num(angle, 0);
      return by(m, f, rotation(x, y, z, angle), x === 0 && y === 0);
    },
    skewX(m, f, a) { return by(m, f, m2d(1, 0, tan(num(a, 0) * PI / 180), 1, 0, 0), true); },
    skewY(m, f, a) { return by(m, f, m2d(1, tan(num(a, 0) * PI / 180), 0, 1, 0, 0), true); },
    multiply(m, f, other) { const n = matrixInit(other); return by(m, f, n[0], n[1]); },
  };
  const constructorInit = (args) => {
    const init = args[0];
    if (init === undefined) return [IDENTITY.slice(), true];
    if ((typeof init === 'object' || typeof init === 'function') && init !== null) {
      const iterator = init[Symbol.iterator];
      if (iterator !== undefined && iterator !== null) return sequence(Array.from(init, Number));
    }
    // A string: in windows only.
    const text = String(init);
    if (!inWindow) throw new TypeError("Failed to construct 'DOMMatrix': a string is only accepted in a window.");
    return parse(text);
  };
  const sequence = (a) => {
    if (a.length === 6) return [m2d(...a), true];
    if (a.length === 16) return [a, false];
    throw new TypeError('The sequence must contain 6 elements for a 2D matrix or 16 elements for a 3D matrix.');
  };
  const typed = (C, args, name) => {
    need(args, 1, `'from${name}' on 'DOMMatrixReadOnly'`);
    if (!(args[0] instanceof C)) throw new TypeError(`The provided value is not of type '${name}'.`);
    return sequence(Array.from(args[0]));
  };

  const RAW = {}; // `new DOMMatrixReadOnly(RAW, elements, is2D)`
  class DOMMatrixReadOnly {
    #m;
    #flat;
    #live = null;
    constructor() {
      const init = arguments[0] === RAW ? [arguments[1], arguments[2]] : constructorInit(arguments);
      this.#m = init[0];
      this.#flat = init[1];
    }
    static {
      // Live: `live.read()` is its (2D) elements, `live.write(elements)`
      // takes every change.
      elements = (o) => { const m = o.#m; return o.#live ? o.#live.read() : m; };
      flat = (o) => o.#flat;
      isMatrix = (o) => #m in o;
      // The result of a mutable operation.
      assign = (o, [m, is2D]) => {
        const live = o.#live;
        if (live) { live.write(m); return o; }
        o.#m = m;
        o.#flat = is2D;
        return o;
      };
      setElement = (o, i, v, third) => {
        const old = elements(o);
        v = +v;
        const is2D = o.#flat && !(third && v !== IDENTITY[i]);
        if (o.#live) {
          const m = old.slice();
          m[i] = v;
          o.#live.write(m);
          return;
        }
        old[i] = v;
        o.#flat = is2D;
      };
      setLiveMatrix = (o, live) => { o.#live = live; };
    }
    static fromMatrix(other = {}) { const [m, f] = matrixInit(other); return new DOMMatrixReadOnly(RAW, m, f); }
    static fromFloat32Array(array32) { const [m, f] = typed(Float32Array, arguments, 'Float32Array'); return new DOMMatrixReadOnly(RAW, m, f); }
    static fromFloat64Array(array64) { const [m, f] = typed(Float64Array, arguments, 'Float64Array'); return new DOMMatrixReadOnly(RAW, m, f); }
    get a() { return elements(this)[0]; }
    get b() { return elements(this)[1]; }
    get c() { return elements(this)[4]; }
    get d() { return elements(this)[5]; }
    get e() { return elements(this)[12]; }
    get f() { return elements(this)[13]; }
    get m11() { return elements(this)[0]; }
    get m12() { return elements(this)[1]; }
    get m13() { return elements(this)[2]; }
    get m14() { return elements(this)[3]; }
    get m21() { return elements(this)[4]; }
    get m22() { return elements(this)[5]; }
    get m23() { return elements(this)[6]; }
    get m24() { return elements(this)[7]; }
    get m31() { return elements(this)[8]; }
    get m32() { return elements(this)[9]; }
    get m33() { return elements(this)[10]; }
    get m34() { return elements(this)[11]; }
    get m41() { return elements(this)[12]; }
    get m42() { return elements(this)[13]; }
    get m43() { return elements(this)[14]; }
    get m44() { return elements(this)[15]; }
    get is2D() { return this.#flat; }
    get isIdentity() {
      const m = elements(this);
      for (let i = 0; i < 16; i++) if (m[i] !== IDENTITY[i]) return false;
      return true;
    }
    translate(tx = 0, ty = 0, tz = 0) { return make(OPS.translate(elements(this), this.#flat, tx, ty, tz)); }
    scale(scaleX = 1, scaleY, scaleZ, originX, originY, originZ) { return make(OPS.scale(elements(this), this.#flat, scaleX, scaleY, scaleZ, originX, originY, originZ)); }
    scaleNonUniform(scaleX = 1, scaleY = 1) { return make(OPS.scale(elements(this), this.#flat, scaleX, scaleY)); }
    scale3d(scale = 1, originX, originY, originZ) { return make(OPS.scale3d(elements(this), this.#flat, scale, originX, originY, originZ)); }
    rotate(rotX = 0, rotY, rotZ) { return make(OPS.rotate(elements(this), this.#flat, rotX, rotY, rotZ)); }
    rotateFromVector(x = 0, y = 0) { return make(OPS.rotateFromVector(elements(this), this.#flat, x, y)); }
    rotateAxisAngle(x = 0, y = 0, z = 0, angle = 0) { return make(OPS.rotateAxisAngle(elements(this), this.#flat, x, y, z, angle)); }
    skewX(sx = 0) { return make(OPS.skewX(elements(this), this.#flat, sx)); }
    skewY(sy = 0) { return make(OPS.skewY(elements(this), this.#flat, sy)); }
    multiply(other = {}) { return make(OPS.multiply(elements(this), this.#flat, other)); }
    flipX() { return make(by(elements(this), this.#flat, m2d(-1, 0, 0, 1, 0, 0), true)); }
    flipY() { return make(by(elements(this), this.#flat, m2d(1, 0, 0, -1, 0, 0), true)); }
    inverse() { return make(invert(elements(this), this.#flat)); }
    transformPoint(point = {}) { return transform([elements(this), this.#flat], pointInit(point)); }
    toFloat32Array() { return new Float32Array(elements(this)); }
    toFloat64Array() { return new Float64Array(elements(this)); }
    toJSON() {
      const m = elements(this);
      const o = { a: m[0], b: m[1], c: m[4], d: m[5], e: m[12], f: m[13] };
      for (let i = 0; i < 16; i++) o[NAMES[i]] = m[i];
      o.is2D = this.#flat;
      o.isIdentity = this.isIdentity;
      return o;
    }
  }
  let isWritableMatrix;
  class DOMMatrix extends DOMMatrixReadOnly {
    #writable;
    static { isWritableMatrix = (o) => #writable in o; }
    constructor() {
      if (arguments[0] === RAW) super(RAW, arguments[1], arguments[2]);
      else super(arguments[0]);
    }
    static fromMatrix(other = {}) { return make(matrixInit(other)); }
    static fromFloat32Array(array32) { return make(typed(Float32Array, arguments, 'Float32Array')); }
    static fromFloat64Array(array64) { return make(typed(Float64Array, arguments, 'Float64Array')); }
    get a() { return elements(this)[0]; } set a(v) { setElement(this, 0, v, false); }
    get b() { return elements(this)[1]; } set b(v) { setElement(this, 1, v, false); }
    get c() { return elements(this)[4]; } set c(v) { setElement(this, 4, v, false); }
    get d() { return elements(this)[5]; } set d(v) { setElement(this, 5, v, false); }
    get e() { return elements(this)[12]; } set e(v) { setElement(this, 12, v, false); }
    get f() { return elements(this)[13]; } set f(v) { setElement(this, 13, v, false); }
    get m11() { return elements(this)[0]; } set m11(v) { setElement(this, 0, v, false); }
    get m12() { return elements(this)[1]; } set m12(v) { setElement(this, 1, v, false); }
    get m13() { return elements(this)[2]; } set m13(v) { setElement(this, 2, v, true); }
    get m14() { return elements(this)[3]; } set m14(v) { setElement(this, 3, v, true); }
    get m21() { return elements(this)[4]; } set m21(v) { setElement(this, 4, v, false); }
    get m22() { return elements(this)[5]; } set m22(v) { setElement(this, 5, v, false); }
    get m23() { return elements(this)[6]; } set m23(v) { setElement(this, 6, v, true); }
    get m24() { return elements(this)[7]; } set m24(v) { setElement(this, 7, v, true); }
    get m31() { return elements(this)[8]; } set m31(v) { setElement(this, 8, v, true); }
    get m32() { return elements(this)[9]; } set m32(v) { setElement(this, 9, v, true); }
    get m33() { return elements(this)[10]; } set m33(v) { setElement(this, 10, v, true); }
    get m34() { return elements(this)[11]; } set m34(v) { setElement(this, 11, v, true); }
    get m41() { return elements(this)[12]; } set m41(v) { setElement(this, 12, v, false); }
    get m42() { return elements(this)[13]; } set m42(v) { setElement(this, 13, v, false); }
    get m43() { return elements(this)[14]; } set m43(v) { setElement(this, 14, v, true); }
    get m44() { return elements(this)[15]; } set m44(v) { setElement(this, 15, v, true); }
    multiplySelf(other = {}) { return assign(this, OPS.multiply(elements(this), flat(this), other)); }
    preMultiplySelf(other = {}) {
      const m = elements(this), f = flat(this), n = matrixInit(other);
      return assign(this, by(n[0], n[1], m, f));
    }
    translateSelf(tx = 0, ty = 0, tz = 0) { return assign(this, OPS.translate(elements(this), flat(this), tx, ty, tz)); }
    scaleSelf(scaleX = 1, scaleY, scaleZ, originX, originY, originZ) { return assign(this, OPS.scale(elements(this), flat(this), scaleX, scaleY, scaleZ, originX, originY, originZ)); }
    scale3dSelf(scale = 1, originX, originY, originZ) { return assign(this, OPS.scale3d(elements(this), flat(this), scale, originX, originY, originZ)); }
    rotateSelf(rotX = 0, rotY, rotZ) { return assign(this, OPS.rotate(elements(this), flat(this), rotX, rotY, rotZ)); }
    rotateFromVectorSelf(x = 0, y = 0) { return assign(this, OPS.rotateFromVector(elements(this), flat(this), x, y)); }
    rotateAxisAngleSelf(x = 0, y = 0, z = 0, angle = 0) { return assign(this, OPS.rotateAxisAngle(elements(this), flat(this), x, y, z, angle)); }
    skewXSelf(sx = 0) { return assign(this, OPS.skewX(elements(this), flat(this), sx)); }
    skewYSelf(sy = 0) { return assign(this, OPS.skewY(elements(this), flat(this), sy)); }
    invertSelf() { return assign(this, invert(elements(this), flat(this))); }
  }
  make = ([m, is2D]) => new DOMMatrix(RAW, m, is2D);
  // [Exposed=Window] members.
  if (inWindow) {
    const member = (P, f) => Object.defineProperty(P, f.name, { value: f, writable: true, configurable: true, enumerable: true });
    member(DOMMatrixReadOnly.prototype, {
      toString() {
        const m = elements(this);
        const list = flat(this) ? ALIASES.map((a) => m[a[2]]) : m;
        if (!list.every(Number.isFinite)) {
          throw new DOMException('Cannot be serialized with NaN or Infinity values.', 'InvalidStateError');
        }
        return `${flat(this) ? 'matrix' : 'matrix3d'}(${list.map((v) => String(v)).join(', ')})`;
      },
    }.toString);
    member(DOMMatrix.prototype, {
      setMatrixValue(transformList) {
        elements(this);
        need(arguments, 1, "'setMatrixValue' on 'DOMMatrix'");
        return assign(this, parse(String(transformList)));
      },
    }.setMatrixValue);
  }

  // ------------------------------------------------------------ quads
  let corners, isQuad;
  class DOMQuad {
    #p;
    constructor() {
      if (arguments[0] === RAW) this.#p = arguments[1].map((c) => new DOMPoint(...c));
      else this.#p = [0, 1, 2, 3].map((i) => pointInit(arguments[i])).map((c) => new DOMPoint(...c));
    }
    static { corners = (q) => q.#p; isQuad = (q) => #p in q; }
    static fromRect(other = {}) {
      const o = dict(other, 'DOMRectInit');
      const h = num(o.height, 0), w = num(o.width, 0), x = num(o.x, 0), y = num(o.y, 0);
      return new DOMQuad(RAW, [[x, y, 0, 1], [x + w, y, 0, 1], [x + w, y + h, 0, 1], [x, y + h, 0, 1]]);
    }
    static fromQuad(other = {}) {
      const o = dict(other, 'DOMQuadInit');
      return new DOMQuad(RAW, [pointInit(o.p1), pointInit(o.p2), pointInit(o.p3), pointInit(o.p4)]);
    }
    get p1() { return this.#p[0]; }
    get p2() { return this.#p[1]; }
    get p3() { return this.#p[2]; }
    get p4() { return this.#p[3]; }
    getBounds() {
      const c = this.#p.map(coords);
      const x = c.map((p) => p[0]), y = c.map((p) => p[1]);
      const left = min(...x), top = min(...y);
      return new DOMRect(left, top, max(...x) - left, max(...y) - top);
    }
    toJSON() { const [p1, p2, p3, p4] = this.#p; return { p1, p2, p3, p4 }; }
  }

  global('DOMPointReadOnly', DOMPointReadOnly);
  global('DOMPoint', DOMPoint);
  global('DOMMatrixReadOnly', DOMMatrixReadOnly);
  global('DOMMatrix', DOMMatrix);
  global('DOMQuad', DOMQuad);
  if (inWindow) {
    global('SVGPoint', DOMPoint);
    global('SVGMatrix', DOMMatrix);
    global('WebKitCSSMatrix', DOMMatrix);
  }

  // The structured-clone steps: a list of the interface's name and
  // numbers, for prelude.js (`N.shared.geometry`).
  const g = S.geometry;
  g.others = (v) => {
    if (isPoint(v)) return [isWritablePoint(v) ? 'DOMPoint' : 'DOMPointReadOnly', ...coords(v)];
    if (isMatrix(v)) {
      const m = elements(v);
      return [isWritableMatrix(v) ? 'DOMMatrix' : 'DOMMatrixReadOnly', ...(flat(v) ? ALIASES.map((a) => m[a[2]]) : m)];
    }
    if (isQuad(v)) return ['DOMQuad', ...corners(v).flatMap(coords)];
    return null;
  };
  g.make = (name, v) => {
    switch (name) {
      case 'DOMPoint': return new DOMPoint(...v);
      case 'DOMPointReadOnly': return new DOMPointReadOnly(...v);
      case 'DOMMatrix': return new DOMMatrix(RAW, ...sequence(v));
      case 'DOMMatrixReadOnly': return new DOMMatrixReadOnly(RAW, ...sequence(v));
      case 'DOMQuad': return new DOMQuad(RAW, [0, 4, 8, 12].map((i) => v.slice(i, i + 4)));
      default: return null;
    }
  };
  // The SVG DOM's points and matrices.
  Object.assign(g, {
    setLive,
    isPoint: isWritablePoint,
    coords,
    // A live DOMMatrix.
    liveMatrix(live) { const m = new DOMMatrix(); setLiveMatrix(m, live); return m; },
    // The [a, b, c, d, e, f] of a DOMMatrix2DInit argument.
    matrix2d(o) { const [m] = fixup(dict(o, 'DOMMatrix2DInit'), true); return ALIASES.map((a) => m[a[2]]); },
    pointInit,
  });
})
