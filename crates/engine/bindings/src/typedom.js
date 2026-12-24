// CSS Typed OM (https://drafts.css-houdini.org/css-typed-om-1/): the value
// objects and their arithmetic, CSS.px() and the like, and the maps of
// inline, rule and computed styles, over the text the style engine takes
// and gives.
(function (N) {
  'use strict';
  const G = globalThis;
  const hidden = new WeakMap();
  const of = (o) => {
    const s = hidden.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const define = (o, d) => Object.defineProperties(o, Object.fromEntries(
    Object.entries(Object.getOwnPropertyDescriptors(d)).map(([k, v]) => [k, Object.assign(v, { enumerable: true })])));
  const expose = (name, C) => {
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };
  const fail = (what) => { throw new TypeError(what); };
  const number = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) fail('The value is not a finite number');
    return n;
  };
  const need = (n, count, what) => {
    if (n < count) fail(`${what}: ${count} argument${count > 1 ? 's' : ''} required, but only ${n} present`);
  };

  // ------------------------------------------------------------ units
  const BASES = ['length', 'angle', 'time', 'frequency', 'resolution', 'flex', 'percent'];
  // Unit (lowercase): [name, base, canonical unit, factor].
  const UNITS = new Map([['number', ['number', null, 'number', 1]], ['percent', ['percent', 'percent', 'percent', 1]]]);
  const fixed = { px: 1, in: 96, cm: 96 / 2.54, mm: 96 / 25.4, Q: 96 / 101.6, pt: 4 / 3, pc: 16 };
  for (const [u, f] of Object.entries(fixed)) UNITS.set(u.toLowerCase(), [u, 'length', 'px', f]);
  const LENGTHS = ['cap', 'ch', 'em', 'ex', 'ic', 'lh', 'rcap', 'rch', 'rem', 'rex', 'ric', 'rlh'];
  for (const p of ['', 's', 'l', 'd']) for (const d of ['w', 'h', 'i', 'b', 'min', 'max']) LENGTHS.push(`${p}v${d}`);
  for (const d of ['w', 'h', 'i', 'b', 'min', 'max']) LENGTHS.push(`cq${d}`);
  for (const u of LENGTHS) UNITS.set(u, [u, 'length', u, 1]);
  for (const [base, to, units] of [
    ['angle', 'deg', { deg: 1, grad: 0.9, rad: 180 / Math.PI, turn: 360 }],
    ['time', 's', { s: 1, ms: 0.001 }],
    ['frequency', 'Hz', { Hz: 1, kHz: 1000 }],
    ['resolution', 'dppx', { dppx: 1, dpi: 1 / 96, dpcm: 2.54 / 96 }],
    ['flex', 'fr', { fr: 1 }],
  ]) for (const [u, f] of Object.entries(units)) UNITS.set(u.toLowerCase(), [u, base, to, f]);
  const unitOf = (u) => UNITS.get(String(u).toLowerCase());

  // ------------------------------------------------------------ types
  // A type is { base: power, ..., percentHint? } without zero powers.
  const unitType = (base) => (base ? { [base]: 1 } : {});
  const powers = (t) => BASES.filter((b) => t[b]).map((b) => `${b}${t[b]}`).join();
  const hinted = (t, hint) => {
    const r = Object.assign({}, t, { percentHint: hint });
    if (hint !== 'percent' && r.percent) {
      r[hint] = (r[hint] || 0) + r.percent;
      delete r.percent;
      if (!r[hint]) delete r[hint];
    }
    return r;
  };
  const sameHint = (a, b) => {
    if (a.percentHint && b.percentHint && a.percentHint !== b.percentHint) return null;
    if (a.percentHint && !b.percentHint) b = hinted(b, a.percentHint);
    else if (b.percentHint && !a.percentHint) a = hinted(a, b.percentHint);
    return [a, b];
  };
  const addTypes = (x, y) => {
    const p = sameHint(x, y);
    if (!p) return null;
    const [a, b] = p;
    if (powers(a) === powers(b)) return Object.assign({}, a, b);
    if (a.percent || b.percent) {
      for (const base of BASES) {
        if (base === 'percent' || !(a[base] || b[base])) continue;
        const [c, d] = [hinted(a, base), hinted(b, base)];
        if (powers(c) === powers(d)) return c;
      }
    }
    return null;
  };
  const multiplyTypes = (x, y) => {
    const p = sameHint(x, y);
    if (!p) return null;
    const r = Object.assign({}, p[0], p[1]);
    for (const b of BASES) {
      const n = (p[0][b] || 0) + (p[1][b] || 0);
      if (n) r[b] = n; else delete r[b];
    }
    return r;
  };
  const inverseType = (t) => {
    const r = Object.assign({}, t);
    for (const b of BASES) if (r[b]) r[b] = -r[b];
    return r;
  };
  const reduce = (types, f) => {
    let t = types[0];
    for (const u of types.slice(1)) if (!(t = f(t, u))) return null;
    return t;
  };

  // ------------------------------------------------------------ values
  const MAKE = {};
  let style, numeric; // what subclasses pass to super()
  class CSSStyleValue {
    constructor(token) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, { property: null, text: '' });
    }
  }
  define(CSSStyleValue.prototype, {
    toString() { return serialize(this); },
  });
  define(CSSStyleValue, {
    parse(property, cssText) {
      need(arguments.length, 2, "Failed to execute 'parse' on 'CSSStyleValue'");
      return parseFor(property, cssText)[0];
    },
    parseAll(property, cssText) {
      need(arguments.length, 2, "Failed to execute 'parseAll' on 'CSSStyleValue'");
      return parseFor(property, cssText);
    },
  });
  // (A value the specification gives no class: its text, for one property.)
  const opaque = (text, property, C = CSSStyleValue) => {
    const v = new C(MAKE);
    Object.assign(of(v), { text, property });
    return v;
  };
  class CSSImageValue extends CSSStyleValue {
    constructor(token) { super(token); }
  }
  class CSSKeywordValue extends CSSStyleValue {
    constructor(value) {
      need(arguments.length, 1, "Failed to construct 'CSSKeywordValue'");
      super(MAKE);
      this.value = value;
    }
  }
  define(CSSKeywordValue.prototype, {
    get value() { return of(this).value; },
    set value(v) {
      v = String(v);
      if (!v) fail('A keyword cannot be empty');
      of(this).value = v;
    },
  });
  class CSSVariableReferenceValue {
    constructor(variable, fallback = null) {
      need(arguments.length, 1, "Failed to construct 'CSSVariableReferenceValue'");
      if (fallback !== null && !(fallback instanceof CSSUnparsedValue)) fail('The fallback is not a CSSUnparsedValue');
      hidden.set(this, { fallback });
      this.variable = variable;
    }
  }
  define(CSSVariableReferenceValue.prototype, {
    get variable() { return of(this).variable; },
    set variable(v) {
      v = String(v);
      if (!v.startsWith('--') || v.length < 3) fail('Not the name of a custom property');
      of(this).variable = v;
    },
    get fallback() { return of(this).fallback; },
  });

  // Objects with indexed members (the list in `hidden`).
  const indexed = (o, list, check) => new Proxy(o, {
    get(t, k) {
      const i = index(k);
      return i === null ? Reflect.get(t, k, t) : list[i];
    },
    has: (t, k) => { const i = index(k); return i === null ? Reflect.has(t, k) : i < list.length; },
    set(t, k, v) {
      const i = index(k);
      if (i === null) return Reflect.set(t, k, v);
      if (!check) return false;
      if (i > list.length) throw new RangeError('The index is past the end');
      list[i] = check(v);
      return true;
    },
    defineProperty(t, k, d) {
      const i = index(k);
      if (i === null) return Reflect.defineProperty(t, k, d);
      if (!check || !('value' in d)) return false;
      if (i > list.length) throw new RangeError('The index is past the end');
      list[i] = check(d.value);
      return true;
    },
    deleteProperty: (t, k) => { const i = index(k); return i === null ? Reflect.deleteProperty(t, k) : i >= list.length; },
    ownKeys: (t) => list.map((_, i) => String(i)).concat(Reflect.ownKeys(t)),
    getOwnPropertyDescriptor(t, k) {
      const i = index(k);
      if (i === null) return Reflect.getOwnPropertyDescriptor(t, k);
      return i < list.length ? { value: list[i], writable: !!check, enumerable: true, configurable: true } : undefined;
    },
  });
  const index = (k) => {
    if (typeof k !== 'string' || !/^(0|[1-9]\d*)$/.test(k)) return null;
    const i = Number(k);
    return i < 4294967295 ? i : null;
  };
  const listed = (C) => {
    const list = Array.prototype;
    define(C.prototype, {
      get length() { return of(this).list.length; },
      entries() { return list.entries.call(of(this).list); },
      keys() { return list.keys.call(of(this).list); },
      values() { return list.values.call(of(this).list); },
      forEach(f, self) { of(this).list.forEach((v, i) => f.call(self, v, i, this)); },
    });
    Object.defineProperty(C.prototype, Symbol.iterator, { value: C.prototype.values, writable: true, configurable: true });
  };
  const withList = (o, list, check) => {
    of(o).list = list;
    const p = indexed(o, list, check);
    hidden.set(p, of(o));
    return p;
  };
  const segment = (v) => (v instanceof CSSVariableReferenceValue ? v : String(v));
  class CSSUnparsedValue extends CSSStyleValue {
    constructor(members) {
      need(arguments.length, 1, "Failed to construct 'CSSUnparsedValue'");
      if (members === null || typeof members !== 'object' && typeof members !== 'function') fail('The members are not a sequence');
      super(MAKE);
      return withList(this, Array.from(members, segment), segment);
    }
  }
  listed(CSSUnparsedValue);

  // ------------------------------------------------------------ numbers
  class CSSNumericValue extends CSSStyleValue {
    constructor(token) { super(token); }
  }
  // <double or CSSNumericValue>.
  const numberish = (v) => (v instanceof CSSNumericValue ? v : new CSSUnitValue(v, 'number'));
  const typeOf = (v) => {
    const s = of(v);
    if (v instanceof CSSUnitValue) return unitType(unitOf(s.unit)[1]);
    if (v instanceof CSSMathNegate) return typeOf(s.value);
    if (v instanceof CSSMathInvert) return inverseType(typeOf(s.value));
    if (v instanceof CSSMathClamp) return reduce([s.lower, s.value, s.upper].map(typeOf), addTypes);
    return reduce(s.values.map(typeOf), v instanceof CSSMathProduct ? multiplyTypes : addTypes);
  };
  const isUnits = (list, unit) => list.every((v) => v instanceof CSSUnitValue && (!unit || of(v).unit === of(list[0]).unit));
  const negate = (v) => {
    if (v instanceof CSSMathNegate) return of(v).value;
    return v instanceof CSSUnitValue ? new CSSUnitValue(-of(v).value, of(v).unit) : new CSSMathNegate(v);
  };
  const invert = (v) => {
    if (v instanceof CSSMathInvert) return of(v).value;
    if (v instanceof CSSUnitValue && of(v).unit === 'number') {
      if (of(v).value === 0) throw new RangeError('Division by zero');
      return new CSSUnitValue(1 / of(v).value, 'number');
    }
    return new CSSMathInvert(v);
  };
  const flat = (C, v, args) => [v, ...args].flatMap((x) => (x instanceof C ? of(x).values : [x]));
  const sum = (v, args) => {
    const all = flat(CSSMathSum, v, args);
    if (isUnits(all, true)) return new CSSUnitValue(all.reduce((n, x) => n + of(x).value, 0), of(all[0]).unit);
    return new CSSMathSum(...all);
  };
  const product = (v, args) => {
    const all = flat(CSSMathProduct, v, args);
    if (isUnits(all)) {
      const other = all.filter((x) => of(x).unit !== 'number');
      if (other.length < 2) {
        return new CSSUnitValue(all.reduce((n, x) => n * of(x).value, 1), other.length ? of(other[0]).unit : 'number');
      }
    }
    return new CSSMathProduct(...all);
  };
  const extreme = (C, f) => function (v, args) {
    const all = flat(C, v, args);
    if (isUnits(all, true)) return new CSSUnitValue(f(...all.map((x) => of(x).value)), of(all[0]).unit);
    return new C(...all);
  };
  const equal = (a, b) => {
    if (a === b) return true;
    if (a.constructor !== b.constructor) return false;
    const [s, t] = [of(a), of(b)];
    if (a instanceof CSSUnitValue) return s.value === t.value && s.unit === t.unit;
    if (a instanceof CSSMathClamp) return ['lower', 'value', 'upper'].every((k) => equal(s[k], t[k]));
    if (s.value) return equal(s.value, t.value);
    return s.values.length === t.values.length && s.values.every((v, i) => equal(v, t.values[i]));
  };
  // A sum value: [[number, Map(unit: power)], ...], or null.
  const unitKey = (m) => Array.from(m).sort().join();
  const sumValue = (v) => {
    const s = of(v);
    if (v instanceof CSSUnitValue) {
      const [, , to, f] = unitOf(s.unit);
      return [[s.value * f, new Map(to === 'number' ? [] : [[to, 1]])]];
    }
    if (v instanceof CSSMathNegate) {
      const r = sumValue(s.value);
      return r && r.map(([n, m]) => [-n, m]);
    }
    if (v instanceof CSSMathInvert) {
      const r = sumValue(s.value);
      if (!r || r.length !== 1) return null;
      return [[1 / r[0][0], new Map(Array.from(r[0][1], ([u, p]) => [u, -p]))]];
    }
    const parts = (v instanceof CSSMathClamp ? [s.lower, s.value, s.upper] : s.values).map(sumValue);
    if (parts.includes(null)) return null;
    if (v instanceof CSSMathSum) {
      const out = new Map();
      for (const [n, m] of parts.flat()) {
        const k = unitKey(m);
        if (out.has(k)) out.get(k)[0] += n; else out.set(k, [n, m]);
      }
      return reduce(Array.from(out.values(), ([, m]) => unitMapType(m)), addTypes) ? Array.from(out.values()) : null;
    }
    if (v instanceof CSSMathProduct) {
      return parts.reduce((a, b) => a.flatMap(([n, m]) => b.map(([o, q]) => {
        const r = new Map(m);
        for (const [u, p] of q) {
          const e = (r.get(u) || 0) + p;
          if (e) r.set(u, e); else r.delete(u);
        }
        return [n * o, r];
      })));
    }
    if (parts.some((p) => p.length !== 1 || unitKey(p[0][1]) !== unitKey(parts[0][0][1]))) return null;
    const n = parts.map((p) => p[0][0]);
    const m = parts[0][0][1];
    if (v instanceof CSSMathClamp) return [[Math.max(n[0], Math.min(n[1], n[2])), m]];
    return [[(v instanceof CSSMathMin ? Math.min : Math.max)(...n), m]];
  };
  const unitMapType = (m) => reduce([{}, ...Array.from(m, ([u, p]) => {
    const base = unitOf(u)[1];
    return base ? { [base]: p } : {};
  })], multiplyTypes);
  const single = ([n, m]) => {
    if (m.size > 1) return null;
    if (!m.size) return new CSSUnitValue(n, 'number');
    const [[u, p]] = m;
    return p === 1 ? new CSSUnitValue(n, u) : null;
  };
  const convert = (v, unit) => {
    const [a, b] = [unitOf(of(v).unit), unitOf(unit)];
    return a[2] === b[2] ? new CSSUnitValue(a === b ? of(v).value : of(v).value * a[3] / b[3], b[0]) : null;
  };
  define(CSSNumericValue.prototype, {
    add(...values) { of(this); return sum(this, values.map(numberish)); },
    sub(...values) { of(this); return sum(this, values.map((v) => negate(numberish(v)))); },
    mul(...values) { of(this); return product(this, values.map(numberish)); },
    div(...values) { of(this); return product(this, values.map((v) => invert(numberish(v)))); },
    min(...values) { of(this); return extreme(CSSMathMin, Math.min)(this, values.map(numberish)); },
    max(...values) { of(this); return extreme(CSSMathMax, Math.max)(this, values.map(numberish)); },
    equals(...values) { of(this); return values.map(numberish).every((v) => equal(this, v)); },
    to(unit) {
      need(arguments.length, 1, "Failed to execute 'to' on 'CSSNumericValue'");
      of(this);
      if (!unitOf(unit)) throw new DOMException(`Not a unit: ${unit}`, 'SyntaxError');
      const s = sumValue(this);
      const v = s && s.length === 1 ? single(s[0]) : null;
      return (v && convert(v, unit)) || fail(`The value cannot be converted to ${unit}`);
    },
    toSum(...units) {
      of(this);
      units = units.map((u) => (unitOf(u) || [null])[0] || (() => { throw new DOMException(`Not a unit: ${u}`, 'SyntaxError'); })());
      const s = sumValue(this);
      let values = s ? s.map(single) : [null];
      if (values.includes(null)) fail('The value is not a sum of units');
      if (!units.length) {
        values.sort((a, b) => (of(a).unit < of(b).unit ? -1 : 1));
        return new CSSMathSum(...values);
      }
      const out = units.map((u) => {
        let n = 0;
        values = values.filter((v) => {
          const c = convert(v, u);
          if (c) n += of(c).value;
          return !c;
        });
        return new CSSUnitValue(n, u);
      });
      if (values.length) fail('The value has other units');
      return new CSSMathSum(...out);
    },
    type() { of(this); return typeOf(this); },
  });
  define(CSSNumericValue, {
    parse(cssText) {
      need(arguments.length, 1, "Failed to execute 'parse' on 'CSSNumericValue'");
      const v = parseNumeric(String(cssText).trim());
      if (!v) throw new DOMException('Not a numeric value', 'SyntaxError');
      return v;
    },
  });
  class CSSUnitValue extends CSSNumericValue {
    constructor(value, unit) {
      need(arguments.length, 2, "Failed to construct 'CSSUnitValue'");
      value = number(value);
      const u = unitOf(unit) || fail(`Not a unit: ${unit}`);
      super(MAKE);
      Object.assign(of(this), { value, unit: u[0] });
    }
  }
  define(CSSUnitValue.prototype, {
    get value() { return of(this).value; },
    set value(v) { of(this).value = number(v); },
    get unit() { return of(this).unit.toLowerCase(); },
  });
  class CSSMathValue extends CSSNumericValue {
    constructor(token, op) {
      super(token);
      of(this).operator = op;
    }
  }
  define(CSSMathValue.prototype, { get operator() { return of(this).operator; } });
  class CSSNumericArray {
    constructor(token, list) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, {});
      return withList(this, list, null);
    }
  }
  listed(CSSNumericArray);
  const variadic = (op, combine) => {
    const C = class extends CSSMathValue {
      constructor(...args) {
        const values = args.map(numberish);
        if (!values.length) throw new DOMException('No values', 'SyntaxError');
        if (!reduce(values.map(typeOf), combine)) fail('The values have incompatible types');
        super(MAKE, op);
        Object.assign(of(this), { values, array: new CSSNumericArray(MAKE, values) });
      }
    };
    define(C.prototype, { get values() { return of(this).array; } });
    return C;
  };
  const unary = (op) => {
    const C = class extends CSSMathValue {
      constructor(arg) {
        need(arguments.length, 1, `Failed to construct a CSS ${op}`);
        const value = numberish(arg);
        super(MAKE, op);
        of(this).value = value;
      }
    };
    define(C.prototype, { get value() { return of(this).value; } });
    return C;
  };
  const CSSMathSum = variadic('sum', addTypes);
  const CSSMathProduct = variadic('product', multiplyTypes);
  const CSSMathMin = variadic('min', addTypes);
  const CSSMathMax = variadic('max', addTypes);
  const CSSMathNegate = unary('negate');
  const CSSMathInvert = unary('invert');
  class CSSMathClamp extends CSSMathValue {
    constructor(lower, value, upper) {
      need(arguments.length, 3, "Failed to construct 'CSSMathClamp'");
      const v = [lower, value, upper].map(numberish);
      if (!reduce(v.map(typeOf), addTypes)) fail('The values have incompatible types');
      super(MAKE, 'clamp');
      Object.assign(of(this), { lower: v[0], value: v[1], upper: v[2] });
    }
  }
  define(CSSMathClamp.prototype, {
    get lower() { return of(this).lower; },
    get value() { return of(this).value; },
    get upper() { return of(this).upper; },
  });

  // ------------------------------------------------------------ transforms
  // The attributes of a component: a converter per name.
  const checked = (test, what) => (v) => {
    if (!(v instanceof CSSNumericValue)) fail('Not a CSSNumericValue');
    if (!test(typeOf(v))) fail(`The value is not ${what}`);
    return v;
  };
  const only = (t, base) => {
    const p = powers(t);
    return p === (base ? `${base}1` : '');
  };
  const length = checked((t) => only(t, 'length'), 'a length');
  const lengthPercentage = checked((t) => only(t, 'length') || only(t, 'percent'), 'a length or percentage');
  const angle = checked((t) => only(t, 'angle'), 'an angle');
  const plain = (v) => {
    v = numberish(v);
    if (!only(typeOf(v), null)) fail('The value is not a number');
    return v;
  };
  const distance = (v) => {
    if (v instanceof CSSNumericValue) return length(v);
    const k = v instanceof CSSKeywordValue ? v : new CSSKeywordValue(v);
    if (k.value.toLowerCase() !== 'none') fail('Not a length or none');
    return k;
  };
  class CSSTransformComponent {
    constructor(token, is2D) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, { is2D });
    }
  }
  define(CSSTransformComponent.prototype, {
    toString() { return componentText(this); },
    get is2D() { return of(this).is2D; },
    // (Skews and perspectives are what they are.)
    set is2D(v) { if (!of(this).fixed) of(this).is2D = !!v; },
    toMatrix() {
      of(this);
      return matrixOf(this);
    },
  });
  const attributes = (C, list) => {
    for (const [k, convertTo] of Object.entries(list)) {
      define(C.prototype, {
        get [k]() { return of(this)[k]; },
        set [k](v) { of(this)[k] = convertTo(v); },
      });
    }
  };
  const px0 = () => new CSSUnitValue(0, 'px');
  class CSSTranslate extends CSSTransformComponent {
    constructor(x, y, z) {
      need(arguments.length, 2, "Failed to construct 'CSSTranslate'");
      const v = { x: lengthPercentage(x), y: lengthPercentage(y), z: z === undefined ? px0() : length(z) };
      super(MAKE, z === undefined);
      Object.assign(of(this), v);
    }
  }
  attributes(CSSTranslate, { x: lengthPercentage, y: lengthPercentage, z: length });
  class CSSRotate extends CSSTransformComponent {
    constructor(...a) {
      need(a.length, 1, "Failed to construct 'CSSRotate'");
      if (a.length > 1 && a.length < 4) fail("Failed to construct 'CSSRotate': an angle, or an axis and an angle");
      const flat2D = a.length === 1;
      const v = flat2D ? { x: plain(0), y: plain(0), z: plain(1), angle: angle(a[0]) }
        : { x: plain(a[0]), y: plain(a[1]), z: plain(a[2]), angle: angle(a[3]) };
      super(MAKE, flat2D);
      Object.assign(of(this), v);
    }
  }
  attributes(CSSRotate, { x: plain, y: plain, z: plain, angle });
  class CSSScale extends CSSTransformComponent {
    constructor(x, y, z) {
      need(arguments.length, 2, "Failed to construct 'CSSScale'");
      const v = { x: plain(x), y: plain(y), z: z === undefined ? plain(1) : plain(z) };
      super(MAKE, z === undefined);
      Object.assign(of(this), v);
    }
  }
  attributes(CSSScale, { x: plain, y: plain, z: plain });
  class CSSSkew extends CSSTransformComponent {
    constructor(ax, ay) {
      need(arguments.length, 2, "Failed to construct 'CSSSkew'");
      const v = { ax: angle(ax), ay: angle(ay) };
      super(MAKE, true);
      Object.assign(of(this), v, { fixed: true });
    }
  }
  attributes(CSSSkew, { ax: angle, ay: angle });
  class CSSSkewX extends CSSTransformComponent {
    constructor(ax) {
      need(arguments.length, 1, "Failed to construct 'CSSSkewX'");
      ax = angle(ax);
      super(MAKE, true);
      Object.assign(of(this), { ax, fixed: true });
    }
  }
  attributes(CSSSkewX, { ax: angle });
  class CSSSkewY extends CSSTransformComponent {
    constructor(ay) {
      need(arguments.length, 1, "Failed to construct 'CSSSkewY'");
      ay = angle(ay);
      super(MAKE, true);
      Object.assign(of(this), { ay, fixed: true });
    }
  }
  attributes(CSSSkewY, { ay: angle });
  class CSSPerspective extends CSSTransformComponent {
    constructor(length) {
      need(arguments.length, 1, "Failed to construct 'CSSPerspective'");
      length = distance(length);
      super(MAKE, false);
      Object.assign(of(this), { length, fixed: true });
    }
  }
  attributes(CSSPerspective, { length: distance });
  const matrix = (m) => {
    if (!(m instanceof DOMMatrixReadOnly)) fail('Not a DOMMatrixReadOnly');
    return m;
  };
  class CSSMatrixComponent extends CSSTransformComponent {
    constructor(m, options = {}) {
      need(arguments.length, 1, "Failed to construct 'CSSMatrixComponent'");
      matrix(m);
      super(MAKE, options && options.is2D !== undefined ? !!options.is2D : m.is2D);
      of(this).matrix = DOMMatrix.fromMatrix(m);
    }
  }
  attributes(CSSMatrixComponent, { matrix });
  const component = (v) => {
    if (!(v instanceof CSSTransformComponent)) fail('Not a CSSTransformComponent');
    return v;
  };
  class CSSTransformValue extends CSSStyleValue {
    constructor(transforms) {
      need(arguments.length, 1, "Failed to construct 'CSSTransformValue'");
      if (transforms === null || typeof transforms !== 'object') fail('The transforms are not a sequence');
      const list = Array.from(transforms, component);
      if (!list.length) fail('A transform needs a component');
      super(MAKE);
      return withList(this, list, component);
    }
  }
  listed(CSSTransformValue);
  define(CSSTransformValue.prototype, {
    get is2D() { return of(this).list.every((c) => c.is2D); },
    toMatrix() {
      const m = new DOMMatrix();
      let flat2D = true;
      for (const c of of(this).list) {
        m.multiplySelf(c.toMatrix());
        flat2D = flat2D && c.is2D;
      }
      return m;
    },
  });
  const matrixOf = (c) => {
    const s = of(c);
    if (c instanceof CSSMatrixComponent) return s.is2D ? new DOMMatrix([s.matrix.a, s.matrix.b, s.matrix.c, s.matrix.d, s.matrix.e, s.matrix.f]) : DOMMatrix.fromMatrix(s.matrix);
    const px = (v) => v.to('px').value;
    const deg = (v) => v.to('deg').value;
    const n = (v) => v.to('number').value;
    const tan = (v) => Math.tan(deg(v) * Math.PI / 180);
    const m = new DOMMatrix();
    if (c instanceof CSSTranslate) return s.is2D ? m.translateSelf(px(s.x), px(s.y)) : m.translateSelf(px(s.x), px(s.y), px(s.z));
    if (c instanceof CSSScale) return s.is2D ? m.scaleSelf(n(s.x), n(s.y)) : m.scaleSelf(n(s.x), n(s.y), n(s.z));
    if (c instanceof CSSRotate) return s.is2D ? m.rotateSelf(deg(s.angle)) : m.rotateAxisAngleSelf(n(s.x), n(s.y), n(s.z), deg(s.angle));
    if (c instanceof CSSPerspective) {
      const p = new DOMMatrix([1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]);
      if (s.length instanceof CSSNumericValue) p.m34 = -1 / Math.max(1, px(s.length));
      return p;
    }
    return new DOMMatrix([1, s.ay ? tan(s.ay) : 0, s.ax ? tan(s.ax) : 0, 1, 0, 0]);
  };

  // ------------------------------------------------------------ text
  const numberText = (n) => {
    if (Object.is(n, -0)) return '0';
    const r = Math.round(n * 1e6) / 1e6;
    return Math.abs(r) < 1e21 && !String(r).includes('e') ? String(r) : r.toFixed(6).replace(/\.?0+$/, '');
  };
  const ident = (s) => (G.CSS && G.CSS.escape ? G.CSS.escape(s) : s);
  const mathText = (v, nested, bare) => {
    const s = of(v);
    if (v instanceof CSSUnitValue) {
      return numberText(s.value) + (s.unit === 'number' ? '' : s.unit === 'percent' ? '%' : s.unit.toLowerCase());
    }
    const list = (name, items) => `${name}(${items.map((x) => mathText(x, true, true)).join(', ')})`;
    if (v instanceof CSSMathMin) return list('min', s.values);
    if (v instanceof CSSMathMax) return list('max', s.values);
    if (v instanceof CSSMathClamp) return list('clamp', [s.lower, s.value, s.upper]);
    const open = bare ? '' : nested ? '(' : 'calc(';
    const close = bare ? '' : ')';
    const part = (x) => mathText(x, true, false);
    if (v instanceof CSSMathNegate) return `${open}-${part(s.value)}${close}`;
    if (v instanceof CSSMathInvert) return `${open}1 / ${part(s.value)}${close}`;
    const op = v instanceof CSSMathSum ? [CSSMathNegate, ' - ', ' + '] : [CSSMathInvert, ' / ', ' * '];
    return open + s.values.map((x, i) => {
      if (!i) return part(x);
      return x instanceof op[0] ? op[1] + part(of(x).value) : op[2] + part(x);
    }).join('') + close;
  };
  const componentText = (c) => {
    const s = of(c);
    const f = (name, ...args) => `${name}(${args.map(String).join(', ')})`;
    if (c instanceof CSSTranslate) return s.is2D ? f('translate', s.x, s.y) : f('translate3d', s.x, s.y, s.z);
    if (c instanceof CSSRotate) return s.is2D ? f('rotate', s.angle) : f('rotate3d', s.x, s.y, s.z, s.angle);
    if (c instanceof CSSScale) {
      if (!s.is2D) return f('scale3d', s.x, s.y, s.z);
      return String(s.x) === String(s.y) ? f('scale', s.x) : f('scale', s.x, s.y);
    }
    if (c instanceof CSSSkew) return s.ay instanceof CSSUnitValue && s.ay.value === 0 ? f('skew', s.ax) : f('skew', s.ax, s.ay);
    if (c instanceof CSSSkewX) return f('skewX', s.ax);
    if (c instanceof CSSSkewY) return f('skewY', s.ay);
    if (c instanceof CSSPerspective) {
      const l = s.length instanceof CSSUnitValue && s.length.value < 0 ? new CSSMathSum(s.length) : s.length;
      return f('perspective', l);
    }
    const m = s.matrix;
    if (s.is2D) return f('matrix', ...[m.a, m.b, m.c, m.d, m.e, m.f].map(numberText));
    return f('matrix3d', ...Array.from(m.toFloat64Array(), numberText));
  };
  const serialize = (v) => {
    const s = of(v);
    if (v instanceof CSSNumericValue) return mathText(v, false, false);
    if (v instanceof CSSKeywordValue) return ident(s.value);
    if (v instanceof CSSUnparsedValue) return unparsedText(s.list);
    if (v instanceof CSSTransformValue) return s.list.map(componentText).join(' ');
    return s.text;
  };
  const unparsedText = (list) => list.map((x, i) => {
    if (typeof x !== 'string') return `var(${x.variable}${x.fallback ? `,${x.fallback}` : ''})`;
    // (Two strings must not grow together into one token.)
    return i && typeof list[i - 1] === 'string' ? `/**/${x}` : x;
  }).join('');

  // ------------------------------------------------------------ parsing
  // Splits text at `sep` (a character, or ' ' for white space) outside of
  // brackets and strings.
  const split = (text, sep) => {
    const out = [];
    let depth = 0, quote = '', start = 0;
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      if (c === '\\') { i++; continue; }
      if (quote) { if (c === quote) quote = ''; continue; }
      if (c === '"' || c === "'") quote = c;
      else if (c === '(' || c === '[' || c === '{') depth++;
      else if (c === ')' || c === ']' || c === '}') depth--;
      else if (!depth && (sep === ' ' ? /\s/.test(c) : c === sep)) {
        out.push(text.slice(start, i));
        start = i + 1;
      }
    }
    out.push(text.slice(start));
    return sep === ' ' ? out.filter(Boolean) : out.map((s) => s.trim());
  };
  const NUMBER = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(%|[a-z]+)?/i;
  const dimension = (text) => {
    const m = NUMBER.exec(text);
    if (!m) return null;
    let [all, n, unit] = m;
    // (`1em` is no exponent: the expression only takes whole ones.)
    const u = unit === undefined ? 'number' : unit === '%' ? 'percent' : unit;
    if (u !== 'number' && u !== 'percent' && /^(number|percent)$/i.test(u) || !unitOf(u)) return null;
    return [new CSSUnitValue(Number(n), u), all.length];
  };
  const parseMath = (text) => {
    let i = 0;
    const ws = () => { const s = i; while (/\s/.test(text[i] || '')) i++; return i > s; };
    const args = () => {
      const out = [];
      for (;;) {
        const v = sumOf();
        if (!v) return null;
        out.push(v);
        ws();
        if (text[i] === ',') { i++; continue; }
        if (text[i] !== ')') return null;
        i++;
        return out;
      }
    };
    const value = () => {
      ws();
      const f = /^(calc|min|max|clamp|)\(/i.exec(text.slice(i));
      if (f) {
        i += f[0].length;
        const list = args();
        if (!list) return null;
        switch (f[1].toLowerCase()) {
          case 'min': return new CSSMathMin(...list);
          case 'max': return new CSSMathMax(...list);
          case 'clamp': return list.length === 3 ? new CSSMathClamp(...list) : null;
          default: return list.length === 1 ? list[0] : null;
        }
      }
      const d = dimension(text.slice(i));
      if (!d) return null;
      i += d[1];
      return d[0];
    };
    const productOf = () => {
      const list = [value()];
      if (!list[0]) return null;
      for (;;) {
        const at = i;
        ws();
        const op = text[i];
        if (op !== '*' && op !== '/') { i = at; break; }
        i++;
        const v = value();
        if (!v) return null;
        list.push(op === '/' ? new CSSMathInvert(v) : v);
      }
      return list.length === 1 ? list[0] : new CSSMathProduct(...list);
    };
    const sumOf = () => {
      const list = [productOf()];
      if (!list[0]) return null;
      for (;;) {
        const at = i;
        const spaced = ws();
        const op = text[i];
        if (!spaced || (op !== '+' && op !== '-') || !/\s/.test(text[i + 1] || '')) { i = at; break; }
        i++;
        const v = productOf();
        if (!v) return null;
        // (Those of one unit are added.)
        const same = v instanceof CSSUnitValue
          ? list.findIndex((o) => o instanceof CSSUnitValue && of(o).unit === of(v).unit) : -1;
        if (same < 0) list.push(op === '-' ? new CSSMathNegate(v) : v);
        else list[same] = new CSSUnitValue(of(list[same]).value + (op === '-' ? -1 : 1) * of(v).value, of(v).unit);
      }
      return list.length === 1 ? list[0] : new CSSMathSum(...list);
    };
    const v = value();
    return v && i === text.length ? v : null;
  };
  const parseNumeric = (text) => {
    const d = dimension(text);
    if (d) return d[1] === text.length ? d[0] : null;
    if (!/^(calc|min|max|clamp)\(.*\)$/is.test(text)) return null;
    try {
      const v = parseMath(text);
      if (!v) return null;
      return v instanceof CSSUnitValue ? new CSSMathSum(v) : v;
    } catch (e) {
      return null;
    }
  };
  // The segments of a value with var() references.
  const parseUnparsed = (text) => {
    const list = [];
    let from = 0;
    const re = /(^|[^\w-])var\(/gi;
    for (let m; (m = re.exec(text));) {
      const open = m.index + m[0].length;
      let depth = 1, i = open;
      while (i < text.length && depth) {
        if (text[i] === '(') depth++;
        else if (text[i] === ')') depth--;
        i++;
      }
      const inside = text.slice(open, depth ? i : i - 1);
      const comma = inside.indexOf(',');
      const name = (comma < 0 ? inside : inside.slice(0, comma)).trim();
      if (!/^--./.test(name)) continue;
      const before = text.slice(from, m.index + m[1].length);
      if (before) list.push(before);
      list.push(new CSSVariableReferenceValue(name, comma < 0 ? null : new CSSUnparsedValue(parseUnparsed(inside.slice(comma + 1)))));
      from = re.lastIndex = i;
    }
    if (from < text.length) list.push(text.slice(from));
    return list;
  };
  const parseTransform = (text) => {
    const parts = [];
    for (const f of split(text.replace(/\)\s*(?=[a-z])/gi, ') '), ' ')) {
      const m = /^([a-z0-9]+)\((.*)\)$/is.exec(f);
      if (!m) return null;
      const a = split(m[2], ',').map((x) => parseNumeric(x));
      const name = m[1].toLowerCase();
      if (name === 'perspective' && /^none$/i.test(m[2].trim())) { parts.push(new CSSPerspective('none')); continue; }
      if (a.includes(null)) return null;
      // (Unitless zero lengths and angles.)
      const l = (v) => (v instanceof CSSUnitValue && v.unit === 'number' && v.value === 0 ? px0() : v);
      const d = (v) => (v instanceof CSSUnitValue && v.unit === 'number' && v.value === 0 ? new CSSUnitValue(0, 'deg') : v);
      const n = (v) => (v instanceof CSSUnitValue && v.unit === 'percent' ? new CSSUnitValue(v.value / 100, 'number') : v);
      const all = a.map((v) => (v instanceof CSSUnitValue ? v.value : NaN));
      switch (name) {
        case 'translate': parts.push(new CSSTranslate(l(a[0]), a[1] ? l(a[1]) : px0())); break;
        case 'translatex': parts.push(new CSSTranslate(l(a[0]), px0())); break;
        case 'translatey': parts.push(new CSSTranslate(px0(), l(a[0]))); break;
        case 'translatez': parts.push(new CSSTranslate(px0(), px0(), l(a[0]))); break;
        case 'translate3d': parts.push(new CSSTranslate(l(a[0]), l(a[1]), l(a[2]))); break;
        case 'rotate': parts.push(new CSSRotate(d(a[0]))); break;
        case 'rotatex': parts.push(new CSSRotate(1, 0, 0, d(a[0]))); break;
        case 'rotatey': parts.push(new CSSRotate(0, 1, 0, d(a[0]))); break;
        case 'rotatez': parts.push(new CSSRotate(0, 0, 1, d(a[0]))); break;
        case 'rotate3d': parts.push(new CSSRotate(a[0], a[1], a[2], d(a[3]))); break;
        case 'scale': parts.push(new CSSScale(n(a[0]), n(a[1] || a[0]))); break;
        case 'scalex': parts.push(new CSSScale(n(a[0]), 1)); break;
        case 'scaley': parts.push(new CSSScale(1, n(a[0]))); break;
        case 'scalez': parts.push(new CSSScale(1, 1, n(a[0]))); break;
        case 'scale3d': parts.push(new CSSScale(n(a[0]), n(a[1]), n(a[2]))); break;
        case 'skew': parts.push(new CSSSkew(d(a[0]), a[1] ? d(a[1]) : new CSSUnitValue(0, 'deg'))); break;
        case 'skewx': parts.push(new CSSSkewX(d(a[0]))); break;
        case 'skewy': parts.push(new CSSSkewY(d(a[0]))); break;
        case 'perspective': parts.push(new CSSPerspective(l(a[0]))); break;
        case 'matrix': case 'matrix3d': parts.push(new CSSMatrixComponent(new DOMMatrixReadOnly(all))); break;
        default: return null;
      }
    }
    return parts.length ? new CSSTransformValue(parts) : null;
  };

  // ------------------------------------------------------------ properties
  // Properties whose values are lists: get() gives the first one.
  const LISTS = new RegExp(`^(${[
    'animation(-(name|duration|delay|direction|fill-mode|iteration-count|play-state|timing-function|composition|timeline|range-start|range-end))?',
    'transition(-(property|duration|delay|timing-function|behavior))?',
    'background-(attachment|blend-mode|clip|image|origin|position|position-x|position-y|repeat|size)',
    '(-webkit-)?mask-(image|clip|composite|mode|origin|position|repeat|size)',
    'box-shadow', 'text-shadow', 'font-family', 'will-change', 'grid-template-(areas|columns|rows)',
    '(scroll|view)-timeline-(name|axis|inset)',
  ].join('|')})$`);
  // Values of these have no class (apart from CSS-wide keywords): pairs,
  // lines of grids, and shorthands.
  const PLAIN = /^(margin|padding|inset|border|border-(top|right|bottom|left|block|inline|block-start|block-end|inline-start|inline-end|width|style|color|image|radius|spacing)|border-.*-radius|(margin|padding|inset|scroll-margin|scroll-padding)-(block|inline)|border-(block|inline)-(width|style|color)|scroll-(margin|padding)|gap|grid-gap|grid-(row|column)-(start|end)|grid-(row|column|area)|outline|font|flex|list-style|vertical-align|background|text-decoration|transition|animation|columns|mask|overflow|place-(content|items|self))$/;
  const COMMAS = (p) => LISTS.test(p) && !p.startsWith('grid-');
  const WIDE = /^(initial|inherit|unset|revert|revert-layer)$/i;
  const propertyName = (p) => {
    p = String(p);
    return p.startsWith('--') ? p : p.toLowerCase();
  };
  const supports = (p, text) => G.CSS.supports(p, text);
  const known = (p) => {
    if (/^--./.test(p)) return true;
    return /^-?[a-z]/.test(p) && supports(p, 'initial');
  };
  const reify = (p, text) => {
    text = text.trim();
    if (p.startsWith('--') || /(^|[^\w-])var\(/i.test(text)) return new CSSUnparsedValue(parseUnparsed(text));
    if (PLAIN.test(p) && !WIDE.test(text)) return opaque(text, p);
    const n = parseNumeric(text);
    if (n) return n;
    if (/^-?[a-z_\u0080-\uffff][\w\u0080-\uffff-]*$|^--[\w-]*$/i.test(text)) {
      // (Colours by name have no class; `currentcolor` is a keyword.)
      const colour = !WIDE.test(text) && !/^currentcolor$/i.test(text)
        && supports(p, '#123456') && supports('color', text);
      return colour ? opaque(text, p) : new CSSKeywordValue(text);
    }
    if (p === 'transform') {
      try { return parseTransform(text) || opaque(text, p); } catch (e) { return opaque(text, p); }
    }
    if (/^url\([^]*\)$/i.test(text) && split(text, ' ').length === 1 && /image|content|cursor|shape-outside/.test(p)) {
      return opaque(text, p, CSSImageValue);
    }
    return opaque(text, p);
  };
  const reifyAll = (p, text) => (COMMAS(p) && !/(^|[^\w-])var\(/i.test(text) ? split(text, ',') : [text]).map((t) => reify(p, t));
  const parseFor = (property, cssText) => {
    const p = propertyName(property);
    const text = String(cssText);
    if (!known(p)) fail(`Not a property: ${property}`);
    if (!p.startsWith('--') && !supports(p, text) || p.startsWith('--') && !text) fail(`Not a value of ${p}: ${text}`);
    return reifyAll(p, normal(p, text));
  };
  // The text as the style engine keeps it.
  let scratch = null;
  const normal = (p, text) => {
    if (p.startsWith('--') || /(^|[^\w-])var\(/i.test(text) || !G.document) return text;
    // (Numbers stay as written: their own objects say what they are.)
    if (parseNumeric(text.trim())) return text;
    scratch = scratch || G.document.createElement('div').style;
    scratch.setProperty(p, text);
    const v = scratch.getPropertyValue(p);
    scratch.removeProperty(p);
    return v || text;
  };
  const zero = (v) => v instanceof CSSUnitValue && of(v).unit === 'number' && of(v).value === 0;
  // The text a value sets for a property (throws if it is none of its).
  const textFor = (p, v) => {
    if (!(v instanceof CSSStyleValue)) {
      v = String(v);
      if (!p.startsWith('--') && !supports(p, v)) fail(`Not a value of ${p}: ${v}`);
      return v;
    }
    const s = of(v);
    if (s.property && s.property !== p) fail(`A value of ${s.property}, not of ${p}`);
    const text = serialize(v);
    if (v instanceof CSSUnparsedValue) return text;
    if (p.startsWith('--')) fail('A custom property takes a CSSUnparsedValue');
    if (v instanceof CSSTransformValue && p !== 'transform') fail(`Not a value of ${p}`);
    if (PLAIN.test(p) && !s.property && !WIDE.test(text) && !/-radius$/.test(p)) fail(`${p} takes text`);
    // (A unitless zero is no length: a number is.)
    if (zero(v) ? supports(p, '1') || supports(p, '1.5') : supports(p, text)) return text;
    // Numbers out of range, or not whole, are for calc() to clamp.
    if (v instanceof CSSUnitValue && !zero(v) && supports(p, `calc(${text})`)) return `calc(${text})`;
    return fail(`Not a value of ${p}: ${text}`);
  };
  const setText = (p, values) => {
    if (!known(p)) fail(`Not a property: ${p}`);
    if (values.length > 1 && !COMMAS(p)) fail(`${p} takes one value`);
    if (values.length > 1 && values.some((v) => v instanceof CSSUnparsedValue || v instanceof CSSVariableReferenceValue)) {
      fail('A value with var() stands alone');
    }
    const text = values.map((v) => textFor(p, v)).join(', ');
    if (!p.startsWith('--') && values.length > 1 && !supports(p, text)) fail(`Not a value of ${p}: ${text}`);
    return text;
  };

  // ------------------------------------------------------------ maps
  // `source`: { get(p), names(), set(p, text), remove(p), clear() }.
  class StylePropertyMapReadOnly {
    constructor(token, source) {
      if (token !== MAKE) fail('Illegal constructor');
      hidden.set(this, { source });
    }
  }
  const read = (map, property) => {
    const { source } = of(map);
    const p = propertyName(property);
    if (!known(p)) fail(`Not a property: ${property}`);
    const text = source.get(p);
    return text ? reifyAll(p, text) : [];
  };
  const entries = function* (map, pick) {
    const { source } = of(map);
    const names = source.names();
    const custom = (n) => (n.startsWith('--') ? 2 : n.startsWith('-') ? 1 : 0);
    names.sort((a, b) => custom(a) - custom(b) || (a < b ? -1 : a > b ? 1 : 0));
    for (const n of names) yield pick(n, () => reifyAll(n, source.get(n)));
  };
  define(StylePropertyMapReadOnly.prototype, {
    get(property) {
      need(arguments.length, 1, "Failed to execute 'get' on 'StylePropertyMapReadOnly'");
      return read(this, property)[0];
    },
    getAll(property) {
      need(arguments.length, 1, "Failed to execute 'getAll' on 'StylePropertyMapReadOnly'");
      return read(this, property);
    },
    has(property) {
      need(arguments.length, 1, "Failed to execute 'has' on 'StylePropertyMapReadOnly'");
      return read(this, property).length > 0;
    },
    get size() { return of(this).source.names().length; },
    entries() { return entries(this, (n, v) => [n, v()]); },
    keys() { return entries(this, (n) => n); },
    values() { return entries(this, (n, v) => v()); },
    forEach(f, ...self) { for (const [k, v] of entries(this, (n, w) => [n, w()])) f.call(self[0], v, k, this); },
  });
  Object.defineProperty(StylePropertyMapReadOnly.prototype, Symbol.iterator,
    { value: StylePropertyMapReadOnly.prototype.entries, writable: true, configurable: true });
  class StylePropertyMap extends StylePropertyMapReadOnly {
    constructor(token, source) { super(token, source); }
  }
  define(StylePropertyMap.prototype, {
    set(property, ...values) {
      need(arguments.length, 1, "Failed to execute 'set' on 'StylePropertyMap'");
      const p = propertyName(property);
      const { source } = of(this);
      if (!known(p)) fail(`Not a property: ${property}`);
      if (!values.length) fail('No value');
      source.set(p, setText(p, values));
    },
    append(property, ...values) {
      need(arguments.length, 1, "Failed to execute 'append' on 'StylePropertyMap'");
      const p = propertyName(property);
      const { source } = of(this);
      if (!known(p)) fail(`Not a property: ${property}`);
      if (!COMMAS(p)) fail(`${p} takes one value`);
      if (!values.length) return;
      const old = source.get(p);
      if (values.some((v) => v instanceof CSSUnparsedValue) || old && /(^|[^\w-])var\(/i.test(old)) fail('A value with var() stands alone');
      const text = values.map((v) => textFor(p, v)).join(', ');
      source.set(p, old ? `${old}, ${text}` : text);
    },
    delete(property) {
      need(arguments.length, 1, "Failed to execute 'delete' on 'StylePropertyMap'");
      const p = propertyName(property);
      const { source } = of(this);
      if (!known(p)) fail(`Not a property: ${property}`);
      source.remove(p);
    },
    clear() { of(this).source.clear(); },
  });
  const declared = (decl) => new StylePropertyMap(MAKE, {
    get: (p) => decl().getPropertyValue(p),
    names: () => Array.from(decl()),
    set: (p, text) => decl().setProperty(p, text),
    remove: (p) => { decl().removeProperty(p); },
    clear: () => { decl().cssText = ''; },
  });
  const kept = (make) => {
    const maps = new WeakMap();
    return (o) => {
      let m = maps.get(o);
      if (!m) maps.set(o, m = make(o));
      return m;
    };
  };
  const inline = kept((e) => declared(() => e.style));
  const rules = kept((r) => declared(() => r.style));
  const computed = kept((e) => {
    const read = (all) => {
      const flat = N.style(e, 'computed', null);
      const out = new Map();
      // (The shorthands come after a `null`: they have values, and are not listed.)
      let i = flat.indexOf(null);
      const listed = i < 0 ? flat.length : i;
      for (i = 0; i < listed; i += 2) if (flat[i + 1] !== '') out.set(flat[i], flat[i + 1]);
      if (all) for (i += 1; i < flat.length; i += 2) if (flat[i + 1] !== '') out.set(flat[i], flat[i + 1]);
      return out;
    };
    return new StylePropertyMapReadOnly(MAKE, {
      get: (p) => read(true).get(p) || '',
      names: () => Array.from(read(false).keys()),
    });
  });
  for (const C of [G.HTMLElement, G.SVGElement, G.MathMLElement]) {
    if (C) define(C.prototype, { get attributeStyleMap() { return inline(this); } });
  }
  if (G.Element) define(G.Element.prototype, { computedStyleMap() { return computed(this); } });
  if (G.CSSStyleRule) define(G.CSSStyleRule.prototype, { get styleMap() { return rules(this); } });

  // ------------------------------------------------------------ CSS.px()
  if (G.CSS) {
    const factories = {};
    for (const [name, , ,] of UNITS.values()) {
      factories[name] = { [name](value) { need(arguments.length, 1, `CSS.${name}`); return new CSSUnitValue(value, name); } }[name];
    }
    define(G.CSS, factories);
  }
  const all = {
    CSSStyleValue, CSSImageValue, CSSKeywordValue, CSSVariableReferenceValue, CSSUnparsedValue, CSSNumericValue,
    CSSUnitValue, CSSMathValue, CSSNumericArray, CSSMathSum, CSSMathProduct, CSSMathMin, CSSMathMax, CSSMathNegate,
    CSSMathInvert, CSSMathClamp, CSSTransformComponent, CSSTranslate, CSSRotate, CSSScale, CSSSkew, CSSSkewX, CSSSkewY,
    CSSPerspective, CSSMatrixComponent, CSSTransformValue, StylePropertyMapReadOnly, StylePropertyMap,
  };
  const lengths = [[CSSStyleValue, 0], [CSSImageValue, 0], [CSSNumericValue, 0], [CSSMathValue, 0], [CSSNumericArray, 0],
    [CSSTransformComponent, 0], [StylePropertyMapReadOnly, 0], [StylePropertyMap, 0], [CSSVariableReferenceValue, 1], [CSSMatrixComponent, 1]];
  for (const [f, value] of lengths) Object.defineProperty(f, 'length', { value, configurable: true });
  for (const [name, C] of Object.entries(all)) {
    Object.defineProperty(C, 'name', { value: name, configurable: true });
    expose(name, C);
  }
})
