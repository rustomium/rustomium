// `ReportingObserver` (see integrity.rs), in window and worker realms,
// loaded on first use. The natives keep the reports the realm got for
// observers with `buffered`; this file keeps the observers.
//
// Spec: https://w3c.github.io/reporting/#observers
(function (N) {
  'use strict';
  const G = globalThis;
  const STATE = new WeakMap();
  const observers = [];
  const brand = (o) => {
    const s = STATE.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };

  // `Report` and its body are dictionaries: plain objects.
  const report = (r) => ({
    type: r[0],
    url: r[1],
    body: { documentURL: r[1], blockedURL: r[2], destination: r[3], reportOnly: r[4] },
  });

  const invoke = () => {
    for (const o of observers.slice()) {
      const st = STATE.get(o);
      if (!st.queue.length) continue;
      const reports = st.queue;
      st.queue = [];
      try {
        st.callback.call(o, reports, o);
      } catch (e) {
        if (typeof G.reportError === 'function') G.reportError(e);
      }
    }
  };
  const add = (st, r) => {
    if (st.types !== null && !st.types.includes(r.type)) return;
    st.queue.push(r);
    if (st.queue.length === 1) N.queueTask(invoke);
  };

  class ReportingObserver {
    constructor(callback, options = undefined) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'ReportingObserver': 1 argument required, but only 0 present.");
      if (typeof callback !== 'function') throw new TypeError("Failed to construct 'ReportingObserver': The callback provided as parameter 1 is not a function.");
      let buffered = false;
      let types = null;
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object' && typeof options !== 'function') {
          throw new TypeError("Failed to construct 'ReportingObserver': The provided value is not of type 'ReportingObserverOptions'.");
        }
        const b = options.buffered;
        if (b !== undefined) buffered = !!b;
        const t = options.types;
        if (t !== undefined) {
          if (t === null || typeof t !== 'object' || typeof t[Symbol.iterator] !== 'function') {
            throw new TypeError("Failed to construct 'ReportingObserver': Failed to read the 'types' property from 'ReportingObserverOptions': The provided value cannot be converted to a sequence.");
          }
          types = Array.from(t, String);
        }
      }
      STATE.set(this, { callback, buffered, types, queue: [] });
    }
    observe() {
      const st = brand(this);
      if (!observers.includes(this)) observers.push(this);
      if (!st.buffered) return;
      st.buffered = false;
      for (const r of N.buffered()) N.queueTask(add, st, report(r));
    }
    disconnect() {
      brand(this);
      const i = observers.indexOf(this);
      if (i >= 0) observers.splice(i, 1);
    }
    takeRecords() {
      const st = brand(this);
      const reports = st.queue;
      st.queue = [];
      return reports;
    }
  }
  for (const k of ['observe', 'disconnect', 'takeRecords']) {
    const d = Object.getOwnPropertyDescriptor(ReportingObserver.prototype, k);
    d.enumerable = true;
    Object.defineProperty(ReportingObserver.prototype, k, d);
  }
  Object.defineProperty(ReportingObserver.prototype, Symbol.toStringTag, { value: 'ReportingObserver', configurable: true });
  Object.defineProperty(G, 'ReportingObserver', { value: ReportingObserver, writable: true, configurable: true, enumerable: false });

  N.registerHook('report', (r) => {
    for (const o of observers) add(STATE.get(o), report(r));
  });
})
