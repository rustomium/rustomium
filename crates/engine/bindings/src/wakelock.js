// Screen Wake Lock (https://w3c.github.io/screen-wake-lock/):
// navigator.wakeLock, WakeLock and WakeLockSentinel ([SecureContext],
// windows only). While a document holds a screen lock the browser keeps the
// display on (an OS power request); locks are released when the document
// is hidden or goes away.
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Navigator) return;
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const brand = (map, o) => {
    const s = map.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const accessor = (proto, name, get, set) => {
    const d = { configurable: true, enumerable: true, get };
    if (set) d.set = set;
    Object.defineProperty(proto, name, d);
  };
  const method = (proto, name, fn, length) => {
    Object.defineProperty(proto, name, { value: fn, writable: true, configurable: true, enumerable: true });
    Object.defineProperty(fn, 'length', { value: length });
    Object.defineProperty(fn, 'name', { value: name });
  };
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const notAllowed = (msg) => new DOMException(`Failed to execute 'request' on 'WakeLock': ${msg}`, 'NotAllowedError');

  // The document's active screen locks ("[[ActiveLocks]]['screen']").
  const active = new Set();

  // ------------------------------------------------------------ WakeLockSentinel
  const S = new WeakMap();
  class WakeLockSentinel extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
    }
  }
  accessor(WakeLockSentinel.prototype, 'released', function () { return brand(S, this).released; });
  accessor(WakeLockSentinel.prototype, 'type', function () { return brand(S, this).type; });
  // https://w3c.github.io/screen-wake-lock/#the-release-method
  method(WakeLockSentinel.prototype, 'release', function release() {
    try {
      brand(S, this);
      releaseLock(this);
      return Promise.resolve();
    } catch (e) {
      return Promise.reject(e);
    }
  }, 0);
  let onrelease = new WeakMap();
  accessor(WakeLockSentinel.prototype, 'onrelease', function () {
    brand(S, this);
    const h = onrelease.get(this);
    return h ? h.fn : null;
  }, function (v) {
    brand(S, this);
    const old = onrelease.get(this);
    if (old) this.removeEventListener('release', old.listener);
    if (typeof v !== 'function' && (typeof v !== 'object' || v === null)) {
      onrelease.delete(this);
      return;
    }
    const target = this;
    const listener = function (e) {
      const fn = onrelease.get(target);
      if (fn && typeof fn.fn === 'function') return fn.fn.call(target, e);
      return undefined;
    };
    onrelease.set(this, { fn: v, listener });
    this.addEventListener('release', listener);
  });
  tag(WakeLockSentinel, 'WakeLockSentinel');

  // "Release a wake lock": the OS request goes with the last lock; the
  // sentinel's `release` event fires at once.
  const releaseLock = (lock) => {
    if (!active.has(lock)) return;
    active.delete(lock);
    if (active.size === 0) N.hold(false);
    const s = S.get(lock);
    s.released = true;
    const e = new Event('release');
    N.trusted(e);
    N.dispatch(lock, e);
  };

  // ------------------------------------------------------------ WakeLock
  class WakeLock {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  // https://w3c.github.io/screen-wake-lock/#the-request-method
  method(WakeLock.prototype, 'request', function request(type) {
    try {
      if (!(this instanceof WakeLock)) throw new TypeError('Illegal invocation');
      const t = type === undefined ? 'screen' : `${type}`;
      if (t !== 'screen') {
        throw new TypeError(`Failed to execute 'request' on 'WakeLock': The provided value '${t}' is not a valid enum value of type WakeLockType.`);
      }
      const doc = G.document;
      if (!N.policyAllowed(doc, 'screen-wake-lock')) {
        throw notAllowed("Access to the feature \"wake-lock\" is disallowed by permissions policy.");
      }
      if (!N.fullyActive()) throw notAllowed('The document is not active.');
      if (doc.visibilityState !== 'visible') throw notAllowed('The requesting page is not visible.');
    } catch (e) {
      return Promise.reject(e);
    }
    return new Promise((resolve, reject) => {
      // The permission: granted unless the user (or the store) denied it;
      // visible documents are not asked (as in current engines).
      const state = N.permission('screen-wake-lock');
      if (state === 'denied') {
        reject(notAllowed('Wake Lock permission request denied.'));
        return;
      }
      // In a task: the document may have been hidden meanwhile.
      setTimeout(() => {
        if (G.document.visibilityState !== 'visible' || !N.fullyActive()) {
          reject(notAllowed('The requesting page is not visible.'));
          return;
        }
        const lock = new WakeLockSentinel(TOKEN);
        S.set(lock, { released: false, type: 'screen' });
        if (active.size === 0) N.hold(true);
        active.add(lock);
        resolve(lock);
      }, 0);
    });
  }, 0);
  tag(WakeLock, 'WakeLock');

  let wakeLock = null;
  accessor(G.Navigator.prototype, 'wakeLock', function wakeLockGetter() {
    if (wakeLock === null) wakeLock = new WakeLock(TOKEN);
    return wakeLock;
  });

  // "Handling document loss of visibility": every screen lock goes.
  // (A capturing listener of the window: it sees the document's event
  // whatever the page does with its own listeners.)
  G.addEventListener('visibilitychange', (e) => {
    if (e.target === G.document && G.document.visibilityState !== 'visible') {
      for (const lock of Array.from(active)) releaseLock(lock);
    }
  }, true);

  for (const [name, K] of [['WakeLock', WakeLock], ['WakeLockSentinel', WakeLockSentinel]]) {
    Object.defineProperty(G, name, { value: K, writable: true, configurable: true, enumerable: false });
  }
})
