// SVG animated attributes, loaded on first use (see workers/lazy.rs,
// `Lazy::SvgAnimated`): part of the compatibility layer (compat.js), whose
// helpers are repeated here. The compatibility prelude installs a stub
// for each property this defines, where this would define it; this
// defines its properties over those stubs (in place: the property order
// is the one of an eager run) and leaves alone anything else.
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const missing = (name) => N.isStub(G, name);
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const SVG_NS = 'http://www.w3.org/2000/svg';

  // ------------------------------------------------------------ SVG animated attributes (filters, text, foreignObject)
  // SVGAnimatedString/Enumeration/Number/Integer/Boolean/Length/NumberList
  // (https://svgwg.org/svg2-draft/types.html) for the filter elements
  // (https://drafts.fxtf.org/filter-effects/#DOMInterfaces), textPath,
  // textLength/lengthAdjust and foreignObject: [SameObject] views of their
  // attribute; baseVal writes back, animVal (no SMIL) reads the same.
  if (G.SVGElement) {
    const TA = {};
    // Present unless it is the stub this prelude replaces.
    const hasOwn = (o, k) => !N.isStub(o, k);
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
      set baseVal(v) {
        const script = this._a === 'href' && this._el instanceof SVGScriptElement;
        const s = script ? N.trustedString(v, 'TrustedScriptURL', 'SVGScriptElement href') : String(v);
        this._el.setAttribute(this._a, s);
      }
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
          // (Explicitly not configurable: defined over a configurable stub.)
          if (!hasOwn(o, prefix + k)) Object.defineProperty(o, prefix + k, { value: v, enumerable: true, configurable: false });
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
    for (const i of ['SVGScriptElement', 'SVGUseElement']) reflectAll(i, { href: ['string', 'href'] });
    // `SVGScriptElement.async`: a plain boolean, unlike the others.
    if (G.SVGScriptElement && !hasOwn(SVGScriptElement.prototype, 'async')) {
      getter(SVGScriptElement.prototype, 'async', function () {
        return this.hasAttribute('async');
      }, function (v) { this.toggleAttribute('async', !!v); });
    }
    const lengths = (names, dflt = '0') => Object.fromEntries(names.map((n) => [n, ['length', n, dflt]]));
    reflectAll('SVGGeometryElement', { pathLength: ['number', 'pathLength', 0] });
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

})
