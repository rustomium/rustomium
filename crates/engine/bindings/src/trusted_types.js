// Trusted Types (see trusted_types.rs), in window and worker realms, loaded on
// first use: the policy factory, the policies and the trusted values.
//
// Spec: https://w3c.github.io/trusted-types/dist/spec/
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const values = new WeakMap();
  const valueOf = (o, type) => {
    const v = values.get(o);
    if (!v || v[0] !== type) throw new TypeError('Illegal invocation');
    return v[1];
  };
  const makeType = (type) => {
    const C = class {
      constructor() {
        if (arguments[0] !== TOKEN) throw new TypeError('Illegal constructor');
        values.set(this, [type, arguments[1]]);
      }
      toString() { return valueOf(this, type); }
      toJSON() { return valueOf(this, type); }
    };
    Object.defineProperty(C, 'name', { value: type });
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: type, configurable: true });
    Object.defineProperty(G, type, { value: C, writable: true, configurable: true, enumerable: false });
    return C;
  };
  const TrustedHTML = makeType('TrustedHTML');
  const TrustedScript = makeType('TrustedScript');
  const TrustedScriptURL = makeType('TrustedScriptURL');
  if (typeof TrustedHTML.fromLiteral !== 'function') {
    for (const [C] of [[TrustedHTML], [TrustedScript], [TrustedScriptURL]]) {
      Object.defineProperty(C, 'fromLiteral', {
        value: function fromLiteral(templateStringsArray) {
          if (!Array.isArray(templateStringsArray) || !Array.isArray(templateStringsArray.raw) ||
              templateStringsArray.length !== 1 || !Object.isFrozen(templateStringsArray)) {
            throw new TypeError(`Failed to execute 'fromLiteral' on '${C.name}': Invalid template literal.`);
          }
          return new C(TOKEN, templateStringsArray[0]);
        },
        writable: true, configurable: true,
      });
    }
  }
  const policies = new WeakMap();
  class TrustedTypePolicy {
    constructor() {
      if (arguments[0] !== TOKEN) throw new TypeError('Illegal constructor');
      policies.set(this, { name: arguments[1], options: arguments[2] });
    }
    get name() {
      const p = policies.get(this);
      if (!p) throw new TypeError('Illegal invocation');
      return p.name;
    }
  }
  const need = (args, count, what) => {
    if (args.length < count) {
      const s = count === 1 ? '' : 's';
      throw new TypeError(`Failed to execute '${what}': ${count} argument${s} required, but only ${args.length} present.`);
    }
  };
  const create = (kind, C) => function (input, ...args) {
    const p = policies.get(this);
    if (!p) throw new TypeError('Illegal invocation');
    need(arguments, 1, `${kind}' on 'TrustedTypePolicy`);
    const f = p.options[kind];
    if (typeof f !== 'function') {
      throw new TypeError(`Failed to execute '${kind}' on 'TrustedTypePolicy': Policy ${p.name}'s TrustedTypePolicyOptions did not specify a '${kind}' member.`);
    }
    const r = f.call(undefined, String(input), ...args);
    return new C(TOKEN, r === undefined || r === null ? '' : String(r));
  };
  for (const [k, C] of [['createHTML', TrustedHTML], ['createScript', TrustedScript], ['createScriptURL', TrustedScriptURL]]) {
    const value = create(k, C);
    Object.defineProperty(value, 'name', { value: k, configurable: true });
    Object.defineProperty(TrustedTypePolicy.prototype, k, { value, writable: true, configurable: true, enumerable: true });
  }
  Object.defineProperty(TrustedTypePolicy.prototype, Symbol.toStringTag, { value: 'TrustedTypePolicy', configurable: true });
  const HTML_NS = 'http://www.w3.org/1999/xhtml';
  let factory = null;
  const EMPTY_HTML = new TrustedHTML(TOKEN, '');
  const EMPTY_SCRIPT = new TrustedScript(TOKEN, '');
  let defaultPolicy = null;
  const created = new Set();
  // The receiver check and the argument count of the factory's operations.
  const check = (f, args = [], count = 0, name = '') => {
    if (f !== factory || !factory) throw new TypeError('Illegal invocation');
    need(args, count, `${name}' on 'TrustedTypePolicyFactory`);
  };
  const isA = (value, type) => {
    const v = values.get(value);
    return v !== undefined && v[0] === type;
  };
  class TrustedTypePolicyFactory {
    constructor() {
      if (arguments[0] !== TOKEN) throw new TypeError('Illegal constructor');
    }
    createPolicy(policyName) {
      check(this, arguments, 1, 'createPolicy');
      const policyOptions = arguments[1];
      const name = String(policyName);
      if (name === 'default' && defaultPolicy) {
        throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy with name \"default\" already exists.");
      }
      const o = policyOptions === undefined || policyOptions === null ? {} : policyOptions;
      if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': The provided value is not of type 'TrustedTypePolicyOptions'.");
      const options = {};
      for (const k of ['createHTML', 'createScript', 'createScriptURL']) {
        const v = o[k];
        if (v !== undefined && v !== null && typeof v !== 'function') {
          throw new TypeError(`Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': The '${k}' property is not a function.`);
        }
        if (v !== undefined && v !== null) options[k] = v;
      }
      if (N.refused(name, created.has(name))) {
        throw new TypeError(`Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy "${name}" disallowed.`);
      }
      const policy = new TrustedTypePolicy(TOKEN, name, options);
      created.add(name);
      if (name === 'default') defaultPolicy = policy;
      return policy;
    }
    isHTML(value) { check(this, arguments, 1, 'isHTML'); return isA(value, 'TrustedHTML'); }
    isScript(value) { check(this, arguments, 1, 'isScript'); return isA(value, 'TrustedScript'); }
    isScriptURL(value) { check(this, arguments, 1, 'isScriptURL'); return isA(value, 'TrustedScriptURL'); }
    get emptyHTML() { check(this); return EMPTY_HTML; }
    get emptyScript() { check(this); return EMPTY_SCRIPT; }
    getAttributeType(tagName, attribute, elementNs = '', attrNs = '') {
      check(this, arguments, 2, 'getAttributeType');
      const tag = String(tagName).toLowerCase();
      const attr = String(attribute).toLowerCase();
      const ens = elementNs === null || elementNs === undefined || elementNs === '' ? HTML_NS : String(elementNs);
      const ans = attrNs === null || attrNs === undefined || attrNs === '' ? null : String(attrNs);
      return N.attributeType(tag, attr, ens, ans === null ? '' : ans);
    }
    getPropertyType(tagName, property, elementNs = '') {
      check(this, arguments, 2, 'getPropertyType');
      const tag = String(tagName).toLowerCase();
      const prop = String(property);
      const ens = elementNs === null || elementNs === undefined || elementNs === '' ? HTML_NS : String(elementNs);
      if (ens === HTML_NS) {
        if (tag === 'iframe' && prop === 'srcdoc') return 'TrustedHTML';
        if (tag === 'script') {
          if (prop === 'innerText' || prop === 'textContent' || prop === 'text') return 'TrustedScript';
          if (prop === 'src') return 'TrustedScriptURL';
        }
      }
      if (prop === 'innerHTML' || prop === 'outerHTML') return 'TrustedHTML';
      return null;
    }
    get defaultPolicy() { check(this); return defaultPolicy; }
  }
  Object.defineProperty(TrustedTypePolicyFactory.prototype, Symbol.toStringTag, { value: 'TrustedTypePolicyFactory', configurable: true });
  for (const n of Object.getOwnPropertyNames(TrustedTypePolicyFactory.prototype)) {
    if (n === 'constructor') continue;
    Object.defineProperty(TrustedTypePolicyFactory.prototype, n, { enumerable: true });
  }
  Object.defineProperty(TrustedTypePolicy.prototype, 'name', { enumerable: true });
  for (const C of [TrustedHTML, TrustedScript, TrustedScriptURL]) {
    Object.defineProperty(C.prototype, 'toString', { enumerable: true });
    Object.defineProperty(C.prototype, 'toJSON', { enumerable: true });
  }
  for (const [n, C] of [['TrustedTypePolicy', TrustedTypePolicy], ['TrustedTypePolicyFactory', TrustedTypePolicyFactory]]) {
    Object.defineProperty(G, n, { value: C, writable: true, configurable: true, enumerable: false });
  }
  factory = new TrustedTypePolicyFactory(TOKEN);
  const CREATE = { TrustedHTML: 'createHTML', TrustedScript: 'createScript', TrustedScriptURL: 'createScriptURL' };
  // 'value': the text of `input` if it is a value of `type`. 'default': what
  // the default policy makes of the string `input` for `sink`, if it has a
  // say ("process value with a default policy").
  N.registerHook('trustedTypes', (what, input, type, sink) => {
    if (what === 'value') {
      const v = values.get(input);
      return v && v[0] === type ? v[1] : undefined;
    }
    const f = defaultPolicy && policies.get(defaultPolicy).options[CREATE[type]];
    if (typeof f !== 'function') return undefined;
    const r = f.call(undefined, input, type, sink);
    return r === undefined || r === null ? undefined : String(r);
  });
  const Scope = G.Window || G.WorkerGlobalScope || G.WorkletGlobalScope;
  const getter = Object.getOwnPropertyDescriptor({
    get trustedTypes() {
      if (this !== undefined && this !== null && this !== G && !(Scope && this instanceof Scope)) {
        throw new TypeError('Illegal invocation');
      }
      return factory;
    },
  }, 'trustedTypes');
  Object.defineProperty(G, 'trustedTypes', { get: getter.get, configurable: true, enumerable: true });
})
