// The Cookie Store API (https://wicg.github.io/cookie-store/), window part:
// `cookieStore.get/getAll/set/delete` and `change` events for changes made
// through this document (`cookieStore` and `document.cookie` writes).
// Reads and writes go through the same privileged path as `document.cookie`
// (N.list / N.write → the network service, which enforces the renderer's
// site lock, HttpOnly, Secure and the cookie prefixes). Receives its
// natives as `N`.
(function (N) {
  'use strict';
  const G = globalThis;
  // Window realms only (worker realms have no document).
  if (!G.EventTarget || typeof G.Window !== 'function' || Object.prototype.hasOwnProperty.call(G, 'cookieStore')) return;
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const doc = () => G.document;
  const ctl = /[\u0000-\u0008\u000A-\u001F\u007F]/;

  function item(c) {
    return {
      name: c[0], value: c[1], domain: c[2], path: c[3], expires: c[4],
      secure: c[5], sameSite: c[6], partitioned: !!c[7],
    };
  }
  function read() {
    const list = N.list(doc());
    return Array.isArray(list) ? list.map(item) : [];
  }
  function docUrl() {
    const d = doc();
    return d ? String(d.URL) : '';
  }
  // CookieStoreGetOptions / a name, with the url check of the spec.
  function query(arg, who) {
    let name;
    if (typeof arg === 'string' || (arg !== undefined && (arg === null || typeof arg !== 'object'))) {
      name = String(arg);
    } else if (arg && typeof arg === 'object') {
      if (arg.name !== undefined) name = String(arg.name);
      if (arg.url !== undefined) {
        let u;
        try { u = new URL(String(arg.url), docUrl()).href; } catch (e) { throw new TypeError(`Failed to execute '${who}' on 'CookieStore': Invalid URL`); }
        if (u.split('#')[0] !== docUrl().split('#')[0]) throw new TypeError(`Failed to execute '${who}' on 'CookieStore': URL must match the document URL`);
      }
    }
    return name;
  }
  const isoDate = (ms) => new Date(ms).toUTCString();

  // https://wicg.github.io/cookie-store/#set-a-cookie
  function cookieString(o, who) {
    const fail = (m) => { throw new TypeError(`Failed to execute '${who}' on 'CookieStore': ${m}`); };
    const name = String(o.name === undefined ? '' : o.name);
    const value = String(o.value === undefined ? '' : o.value);
    const trim = (s) => s.replace(/^[\t ]+|[\t ]+$/g, '');
    if (trim(name) !== name || trim(value) !== value) fail('Cookie name and value cannot have leading or trailing whitespace.');
    if (ctl.test(name) || ctl.test(value) || name.includes(';') || name.includes('=') || value.includes(';')) fail('Cookie name or value contains invalid characters.');
    if (name === '' && value === '') fail('Cookie name and value cannot both be empty.');
    if (name.length + value.length > 4096) fail('Cookie name and value are too long.');
    const lower = name.toLowerCase();
    let host = '';
    try { host = new URL(docUrl()).hostname; } catch (e) { /* cookie-averse */ }
    let out = name === '' ? value : `${name}=${value}`;
    if (o.domain !== undefined && o.domain !== null) {
      const domain = String(o.domain);
      if (domain.startsWith('.')) fail('Cookie domain cannot start with a dot.');
      if (host !== domain && !host.endsWith('.' + domain)) fail('Cookie domain must domain-match the current host.');
      if (lower.startsWith('__host-')) fail('__Host- cookies cannot have a domain.');
      if (domain.length > 1024) fail('Cookie domain is too long.');
      out += `; Domain=${domain}`;
    }
    let path = '/';
    if (o.path !== undefined && o.path !== null) {
      path = String(o.path);
      if (!path.startsWith('/')) fail("Cookie path must start with '/'.");
      if (!path.endsWith('/')) path += '/';
      if (lower.startsWith('__host-') && path !== '/') fail("__Host- cookies must have the path '/'.");
      if (path.length > 1024) fail('Cookie path is too long.');
    }
    out += `; Path=${path}`;
    if (o.expires !== undefined && o.expires !== null) {
      const ms = Number(o.expires);
      if (Number.isFinite(ms)) out += `; Expires=${isoDate(ms)}`;
    }
    // Secure contexts only (http://localhost included): always Secure.
    if (docUrl().startsWith('https:') || G.isSecureContext === true) out += '; Secure';
    const ss = o.sameSite === undefined ? 'strict' : String(o.sameSite);
    if (ss !== 'strict' && ss !== 'lax' && ss !== 'none') fail(`The provided value '${ss}' is not a valid enum value of type CookieSameSite.`);
    out += `; SameSite=${ss[0].toUpperCase()}${ss.slice(1)}`;
    // CHIPS: a cookie partitioned by the top-level site (third-party
    // frames can only set these).
    if (o.partitioned) out += '; Partitioned';
    return { text: out, name, value, path, domain: o.domain === undefined ? null : o.domain };
  }

  let token = false;
  class CookieChangeEvent extends Event {
    constructor(type, init = {}) {
      super(type, init);
      const freeze = (a) => Object.freeze(Array.isArray(a) ? a.slice() : []);
      Object.defineProperty(this, 'changed', { value: freeze(init.changed), enumerable: true });
      Object.defineProperty(this, 'deleted', { value: freeze(init.deleted), enumerable: true });
    }
  }
  class CookieStore extends EventTarget {
    constructor() {
      if (!token) illegal();
      super();
      this.onchange = null;
    }
    get(arg) {
      try {
        if (arg === undefined) throw new TypeError("Failed to execute 'get' on 'CookieStore': 1 argument required, but only 0 present.");
        const name = query(arg, 'get');
        const found = read().find((c) => name === undefined || c.name === name);
        return Promise.resolve(found || null);
      } catch (e) { return Promise.reject(e); }
    }
    getAll(arg) {
      try {
        const name = query(arg, 'getAll');
        return Promise.resolve(read().filter((c) => name === undefined || c.name === name));
      } catch (e) { return Promise.reject(e); }
    }
    set(a, b) {
      try {
        const o = (a && typeof a === 'object') ? a : { name: a, value: b };
        const c = cookieString(o, 'set');
        N.write(doc(), c.text);
        const expired = o.expires !== undefined && o.expires !== null && Number(o.expires) <= Date.now();
        this._notify(c, expired);
        return Promise.resolve(undefined);
      } catch (e) { return Promise.reject(e); }
    }
    delete(arg) {
      try {
        const o = (arg && typeof arg === 'object') ? Object.assign({}, arg) : { name: arg };
        if (o.name === undefined) throw new TypeError("Failed to execute 'delete' on 'CookieStore': required member name is undefined.");
        const c = cookieString({ name: o.name, value: '', domain: o.domain, path: o.path, expires: 0, sameSite: 'strict' }, 'delete');
        const existed = read().some((x) => x.name === c.name);
        N.write(doc(), c.text);
        if (existed) this._notify(c, true);
        return Promise.resolve(undefined);
      } catch (e) { return Promise.reject(e); }
    }
    _notify(c, deleted) {
      const entry = deleted
        ? { name: c.name, value: undefined, path: c.path, domain: c.domain, partitioned: false }
        : read().find((x) => x.name === c.name) || null;
      if (!entry) return;
      queueMicrotask(() => {
        const e = new CookieChangeEvent('change', deleted ? { deleted: [entry] } : { changed: [entry] });
        this.dispatchEvent(e);
        if (typeof this.onchange === 'function') this.onchange.call(this, e);
      });
    }
  }
  token = true;
  const store = new CookieStore();
  token = false;
  Object.defineProperty(CookieStore.prototype, Symbol.toStringTag, { value: 'CookieStore', configurable: true });
  Object.defineProperty(CookieChangeEvent.prototype, Symbol.toStringTag, { value: 'CookieChangeEvent', configurable: true });
  const define = (name, value) => Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  // [SecureContext]: the realm's URL is not known yet when this runs, so
  // the check happens on access (`undefined` in insecure contexts).
  Object.defineProperty(G, 'cookieStore', {
    get() { return G.isSecureContext === false ? undefined : store; },
    configurable: true, enumerable: true,
  });
  define('CookieStore', CookieStore);
  define('CookieChangeEvent', CookieChangeEvent);
})
