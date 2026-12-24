// Geolocation (https://w3c.github.io/geolocation/): navigator.geolocation
// and the interfaces of its results. The browser asks the user for the
// permission, reads the position from the operating system and sends it
// here while a request waits (geolocation.rs).
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Navigator) return;
  const { setTimeout, clearTimeout } = G;
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const brand = (map, o) => {
    const s = map.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const define = (o, d) => Object.defineProperties(o, Object.fromEntries(
    Object.entries(Object.getOwnPropertyDescriptors(d)).map(([k, v]) => [k, Object.assign(v, { enumerable: true })])));
  const expose = (name, C) => {
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };

  // ------------------------------------------------------------ results
  const V = new WeakMap(); // the values of a result
  const COORDS = ['accuracy', 'latitude', 'longitude', 'altitude', 'altitudeAccuracy', 'heading', 'speed'];
  const readers = (C, names) => {
    for (const k of names) define(C.prototype, { get [k]() { return brand(V, this)[k]; } });
  };
  class GeolocationCoordinates {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  readers(GeolocationCoordinates, COORDS);
  define(GeolocationCoordinates.prototype, {
    toJSON() { const v = brand(V, this); return Object.fromEntries(COORDS.map((k) => [k, v[k]])); },
  });
  class GeolocationPosition {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  readers(GeolocationPosition, ['coords', 'timestamp']);
  define(GeolocationPosition.prototype, {
    toJSON() { const v = brand(V, this); return { timestamp: v.timestamp, coords: v.coords.toJSON() }; },
  });
  class GeolocationPositionError {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  readers(GeolocationPositionError, ['code', 'message']);
  const [DENIED, UNAVAILABLE, TIMEOUT] = [1, 2, 3];
  for (const [k, value] of [['PERMISSION_DENIED', DENIED], ['POSITION_UNAVAILABLE', UNAVAILABLE], ['TIMEOUT', TIMEOUT]]) {
    Object.defineProperty(GeolocationPositionError, k, { value, enumerable: true });
    Object.defineProperty(GeolocationPositionError.prototype, k, { value, enumerable: true });
  }
  const make = (C, values) => {
    const o = new C(TOKEN);
    V.set(o, values);
    return o;
  };

  // ------------------------------------------------------------ requests
  // {id, watch, success, error, high, timeout, maximumAge, timer, sent}
  const active = new Map(); // by id: those that wait for a position
  const starting = new Map(); // those whose permission is asked for
  let ids = 0;
  let last = null; // the newest position's values

  const later = (f) => setTimeout(f, 0);
  const wait = () => {
    let high = null;
    for (const r of active.values()) high = high || r.high;
    N.watch(high);
  };
  const finish = (r) => {
    clearTimeout(r.timer);
    r.timer = 0;
    if (r.watch) return;
    if (active.delete(r.id) && active.size === 0) N.watch(null);
  };
  const live = (r) => active.get(r.id) === r;
  const fail = (r, code, message) => {
    finish(r);
    const { error } = r;
    if (error) later(() => error.call(undefined, make(GeolocationPositionError, { code, message })));
  };
  const succeed = (r, p) => {
    finish(r);
    // A watch hears of changes.
    if (r.watch && r.sent && COORDS.every((k) => r.sent[k] === p[k])) return;
    r.sent = p;
    later(() => {
      if (r.watch && !live(r)) return;
      const coords = make(GeolocationCoordinates, p);
      r.success.call(undefined, make(GeolocationPosition, { coords, timestamp: p.timestamp }));
    });
  };

  // https://w3c.github.io/geolocation/#dfn-acquire-a-position
  const acquire = (r) => {
    active.set(r.id, r);
    if (last && r.maximumAge > 0 && Date.now() - last.timestamp <= r.maximumAge) {
      succeed(r, last);
      if (!r.watch) return;
    } else if (r.timeout === 0) {
      fail(r, TIMEOUT, 'Timeout expired');
      if (!r.watch) return;
    } else if (r.timeout < 0x7fffffff) {
      r.timer = setTimeout(() => fail(r, TIMEOUT, 'Timeout expired'), r.timeout);
    }
    wait();
  };
  const whenVisible = (r) => {
    const doc = G.document;
    if (!doc || doc.visibilityState !== 'hidden') { acquire(r); return; }
    doc.addEventListener('visibilitychange', () => { if (starting.has(r.id)) begin(r); }, { once: true });
    starting.set(r.id, r);
  };
  const begin = (r) => {
    starting.delete(r.id);
    whenVisible(r);
  };
  const refused = (r) => {
    starting.delete(r.id);
    active.set(r.id, r);
    fail(r, DENIED, 'User denied Geolocation');
    active.delete(r.id);
  };
  // https://w3c.github.io/geolocation/#dfn-request-a-position
  let asking = false;
  const request = (r) => {
    if (!N.fullyActive()) { fail(r, UNAVAILABLE, 'The document is not active.'); return; }
    if (!G.isSecureContext) { fail(r, DENIED, 'Only secure origins are allowed (see: https://w3c.github.io/webappsec-secure-contexts/).'); return; }
    const state = N.state();
    starting.set(r.id, r);
    if (state === 'granted') { begin(r); return; }
    if (state !== 'prompt') { refused(r); return; }
    r.asking = true;
    if (asking) return;
    asking = N.ask((answer) => {
      asking = false;
      for (const w of [...starting.values()]) {
        if (!w.asking) continue;
        w.asking = false;
        if (answer === 'granted') begin(w); else refused(w);
      }
    });
    if (!asking) refused(r);
  };
  // A position, or the code of an error.
  N.registerHook('position', (result) => {
    if (typeof result === 'string') {
      last = JSON.parse(result);
      for (const r of [...active.values()]) succeed(r, last);
      return;
    }
    if (result === DENIED) last = null;
    for (const r of [...active.values()]) {
      fail(r, result, result === DENIED ? 'User denied Geolocation' : 'Failed to get a position.');
      if (result === DENIED) active.delete(r.id);
    }
    if (active.size === 0) N.watch(null);
  });

  // ------------------------------------------------------------ Geolocation
  const clamp = (v, missing) => {
    if (v === undefined) return missing;
    const n = Number(v);
    return Number.isNaN(n) ? 0 : Math.min(Math.max(Math.round(n), 0), 0xffffffff);
  };
  const parse = (what, args, watch) => {
    const [success, error, options] = args;
    const bad = (m) => { throw new TypeError(`Failed to execute '${what}' on 'Geolocation': ${m}`); };
    if (args.length < 1) bad('1 argument required, but only 0 present.');
    if (typeof success !== 'function') bad("parameter 1 is not of type 'Function'.");
    if (error !== undefined && error !== null && typeof error !== 'function') bad("parameter 2 is not of type 'Function'.");
    if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
      bad("The provided value is not of type 'PositionOptions'.");
    }
    const o = options || {};
    const high = !!o.enableHighAccuracy;
    const maximumAge = clamp(o.maximumAge, 0);
    const timeout = clamp(o.timeout, 0xffffffff);
    return { id: ++ids, watch, success, error: error || null, high, maximumAge, timeout, timer: 0, sent: null, asking: false };
  };
  const self = new WeakSet();
  class Geolocation {
    constructor(token) { if (token !== TOKEN) illegal(); self.add(this); }
  }
  const check = (o) => { if (!self.has(o)) throw new TypeError('Illegal invocation'); };
  define(Geolocation.prototype, {
    getCurrentPosition(success, error = undefined, options = undefined) {
      check(this);
      request(parse('getCurrentPosition', arguments, false));
    },
    watchPosition(success, error = undefined, options = undefined) {
      check(this);
      const r = parse('watchPosition', arguments, true);
      request(r);
      return r.id;
    },
    clearWatch(watchId) {
      check(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'clearWatch' on 'Geolocation': 1 argument required, but only 0 present.");
      const id = watchId | 0;
      const r = active.get(id) || starting.get(id);
      if (!r || !r.watch) return;
      clearTimeout(r.timer);
      starting.delete(id);
      if (active.delete(id) && active.size === 0) N.watch(null);
    },
  });
  expose('Geolocation', Geolocation);
  expose('GeolocationCoordinates', GeolocationCoordinates);
  expose('GeolocationPosition', GeolocationPosition);
  expose('GeolocationPositionError', GeolocationPositionError);
  const geolocation = new Geolocation(TOKEN);
  define(G.Navigator.prototype, { get geolocation() { return geolocation; } });
})
