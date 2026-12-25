// XPath (https://dom.spec.whatwg.org/#xpath), loaded on first use (see
// workers/lazy.rs). The expressions are parsed and evaluated by
// rustomium_dom::xpath.
(function (N) {
  'use strict';
  const G = globalThis;
  // What `N.evaluate` answers instead of a value.
  const SYNTAX = 1, NOT_NODES = 3;
  const TOKEN = {};
  const global = (name, value) => Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const need = (args, n, what) => {
    if (args.length < n) throw new TypeError(`Failed to execute ${what}: ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
  };
  const KINDS = ['ANY_TYPE', 'NUMBER_TYPE', 'STRING_TYPE', 'BOOLEAN_TYPE', 'UNORDERED_NODE_ITERATOR_TYPE',
    'ORDERED_NODE_ITERATOR_TYPE', 'UNORDERED_NODE_SNAPSHOT_TYPE', 'ORDERED_NODE_SNAPSHOT_TYPE',
    'ANY_UNORDERED_NODE_TYPE', 'FIRST_ORDERED_NODE_TYPE'];

  class XPathResult {
    #type;
    #value;
    #next = 0;
    #version;
    constructor(token = null, type, value) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      this.#type = type;
      this.#value = value;
      this.#version = N.domVersion();
    }
    #is(ok, what) {
      if (!ok) throw new TypeError(`The result type is not ${what}.`);
    }
    get resultType() { return this.#type; }
    get numberValue() { this.#is(this.#type === 1, 'a number'); return this.#value; }
    get stringValue() { this.#is(this.#type === 2, 'a string'); return this.#value; }
    get booleanValue() { this.#is(this.#type === 3, 'a boolean'); return this.#value; }
    get singleNodeValue() { this.#is(this.#type >= 8, 'a single node'); return this.#value[0] || null; }
    get invalidIteratorState() { return (this.#type === 4 || this.#type === 5) && this.#version !== N.domVersion(); }
    get snapshotLength() { this.#is(this.#type === 6 || this.#type === 7, 'a snapshot'); return this.#value.length; }
    iterateNext() {
      this.#is(this.#type === 4 || this.#type === 5, 'an iterator');
      if (this.#version !== N.domVersion()) {
        throw new DOMException('The document has mutated since the result was returned.', 'InvalidStateError');
      }
      return this.#next < this.#value.length ? this.#value[this.#next++] : null;
    }
    snapshotItem(index) {
      const v = this.#value;
      this.#is(this.#type === 6 || this.#type === 7, 'a snapshot');
      need(arguments, 1, "'snapshotItem' on 'XPathResult'");
      return v[index >>> 0] || null;
    }
  }
  KINDS.forEach((k, value) => {
    for (const o of [XPathResult, XPathResult.prototype]) Object.defineProperty(o, k, { value, enumerable: true });
  });

  const syntax = (text) => { throw new DOMException(`The string '${text}' is not a valid XPath expression.`, 'SyntaxError'); };
  const notNodes = () => { throw new TypeError('The result is not a node set, and therefore cannot be converted to the desired type.'); };
  const resolverOf = (resolver, what) => {
    if (resolver === null || resolver === undefined) return null;
    if (typeof resolver !== 'object' && typeof resolver !== 'function') throw new TypeError(`Failed to execute ${what}: The resolver is not an object.`);
    return resolver;
  };
  // An expression: its text with the namespace of each prefix.
  const compile = (text, resolver) => {
    const prefixes = N.prefixes(text);
    if (prefixes === null) syntax(text);
    const spaces = [];
    for (const p of prefixes) {
      let url = null;
      if (resolver) {
        // A callback interface: a function, or an object with the method.
        const f = typeof resolver === 'function' ? resolver : resolver.lookupNamespaceURI;
        if (typeof f !== 'function') throw new TypeError('The resolver has no lookupNamespaceURI function.');
        url = Reflect.apply(f, typeof resolver === 'function' ? undefined : resolver, [p]);
      }
      if (url === null || url === undefined) {
        throw new DOMException(`The string '${text}' contains unresolvable namespaces.`, 'NamespaceError');
      }
      spaces.push(p, String(url));
    }
    return [text, spaces];
  };
  const run = ([text, spaces], node, type, what) => {
    if (!(node instanceof Node)) throw new TypeError(`Failed to execute ${what}: The context node is not of type 'Node'.`);
    type &= 0xffff;
    if (type > 9 || node.nodeType === 10) {
      throw new DOMException(type > 9 ? 'The result type is not supported.' : 'The node provided is not a valid context node.', 'NotSupportedError');
    }
    // The value as its own type, or converted to a number, string or
    // boolean.
    const value = N.evaluate(text, spaces, node, type >= 1 && type <= 3 ? type : 0);
    if (value === SYNTAX) syntax(text);
    if (value === NOT_NODES) notNodes();
    const [kind, v] = value;
    if (type > 3 && kind !== 4) notNodes();
    return new XPathResult(TOKEN, type === 0 ? kind : type, v);
  };
  const checkResult = (result, what) => {
    if (result !== null && result !== undefined && !(result instanceof XPathResult)) {
      throw new TypeError(`Failed to execute ${what}: The result is not of type 'XPathResult'.`);
    }
  };

  class XPathExpression {
    #compiled;
    constructor(token = null, compiled) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      this.#compiled = compiled;
    }
    evaluate(contextNode, type = 0, result = null) {
      const c = this.#compiled, what = "'evaluate' on 'XPathExpression'";
      need(arguments, 1, what);
      checkResult(result, what);
      return run(c, contextNode, type, what);
    }
  }
  // The members of XPathEvaluatorBase, for objects `check` accepts.
  const base = (name, check) => ({
    createExpression(expression, resolver = null) {
      check(this);
      const what = `'createExpression' on '${name}'`;
      need(arguments, 1, what);
      return new XPathExpression(TOKEN, compile(String(expression), resolverOf(resolver, what)));
    },
    createNSResolver(nodeResolver) {
      check(this);
      const what = `'createNSResolver' on '${name}'`;
      need(arguments, 1, what);
      if (!(nodeResolver instanceof Node)) throw new TypeError(`Failed to execute ${what}: The argument is not of type 'Node'.`);
      return nodeResolver;
    },
    evaluate(expression, contextNode, resolver = null, type = 0, result = null) {
      check(this);
      const what = `'evaluate' on '${name}'`;
      need(arguments, 2, what);
      if (!(contextNode instanceof Node)) throw new TypeError(`Failed to execute ${what}: The context node is not of type 'Node'.`);
      checkResult(result, what);
      return run(compile(String(expression), resolverOf(resolver, what)), contextNode, type, what);
    },
  });
  const define = (proto, methods) => {
    for (const name of Object.keys(methods)) {
      Object.defineProperty(proto, name, { value: methods[name], writable: true, configurable: true, enumerable: true });
    }
  };
  let isEvaluator;
  class XPathEvaluator {
    #brand = true;
    static { isEvaluator = (o) => o !== null && typeof o === 'object' && #brand in o; }
  }
  const illegal = () => { throw new TypeError('Illegal invocation'); };
  define(XPathEvaluator.prototype, base('XPathEvaluator', (o) => { if (!isEvaluator(o)) illegal(); }));
  define(Document.prototype, base('Document', (o) => { if (!(o instanceof Node) || o.nodeType !== 9) illegal(); }));
  global('XPathResult', XPathResult);
  global('XPathExpression', XPathExpression);
  global('XPathEvaluator', XPathEvaluator);
})
