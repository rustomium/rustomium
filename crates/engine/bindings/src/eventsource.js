// Server-sent events (see eventsource.rs and netstream.rs): `EventSource`,
// in window and worker realms. The connection is a streamed request
// (`N.netStream(..., 'events')`) whose body the natives parse; this file
// keeps the event source's state: readyState, the last event ID and the
// reconnection time, and fires its events.
//
// Spec: https://html.spec.whatwg.org/multipage/server-sent-events.html
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const fire = (target, ev) => N.dispatch(target, N.trusted(ev) || ev);
  const fail = (msg, name) => new DOMException(msg, name);
  const usv = (v) => {
    const s = String(v);
    return typeof s.toWellFormed === 'function' ? s.toWellFormed() : s;
  };
  const logError = (msg) => {
    try { if (G.console && typeof G.console.error === 'function') G.console.error(msg); } catch (e) { /* ignore */ }
  };
  // The timer functions as they were when the API was first used.
  const setTimer = G.setTimeout;
  const clearTimer = G.clearTimeout;

  const CONNECTING = 0, OPEN = 1, CLOSED = 2;
  // The default reconnection time (a few seconds, as in other browsers).
  const DEFAULT_RETRY = 3000;

  const STATE = new WeakMap();
  const brand = (o) => {
    const s = STATE.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };

  const baseURL = () => {
    try { if (G.document) return G.document.baseURI; } catch (e) { /* no document */ }
    try { return G.location.href; } catch (e) { return undefined; }
  };

  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  function handler(P, name) {
    const slot = new WeakMap();
    def(P, 'on' + name, {
      get() { brand(this); const h = slot.get(this); return h ? h.fn : null; },
      set(v) {
        brand(this);
        const old = slot.get(this);
        if (old) this.removeEventListener(name, old.listener);
        if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
          const fn = v;
          const listener = function (e) {
            if (typeof fn !== 'function') return;
            const r = fn.call(this, e);
            if (r === false) e.preventDefault();
          };
          slot.set(this, { fn, listener });
          this.addEventListener(name, listener);
        } else {
          slot.delete(this);
        }
      },
    });
  }

  // The essence of the response's MIME type is text/event-stream.
  function isEventStream(headers) {
    let value = null;
    for (let i = 0; i + 1 < headers.length; i += 2) {
      if (String(headers[i]).toLowerCase() === 'content-type') value = headers[i + 1];
    }
    if (value === null) return false;
    const essence = String(value).split(';')[0].replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '').toLowerCase();
    return essence === 'text/event-stream';
  }

  function contentType(headers) {
    for (let i = 0; i + 1 < headers.length; i += 2) {
      if (String(headers[i]).toLowerCase() === 'content-type') return headers[i + 1];
    }
    return '';
  }

  const originOf = (url) => {
    try { return new URL(url).origin; } catch (e) { return 'null'; }
  };

  class EventSource extends EventTarget {
    constructor(url, eventSourceInitDict = undefined) {
      if (!new.target) throw new TypeError("Failed to construct 'EventSource': Please use the 'new' operator, this DOM object constructor cannot be called as a function.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'EventSource': 1 argument required, but only 0 present.");
      const text = usv(url);
      const init = eventSourceInitDict;
      if (init !== undefined && init !== null && typeof init !== 'object' && typeof init !== 'function') {
        throw new TypeError("Failed to construct 'EventSource': The provided value is not of type 'EventSourceInit'.");
      }
      const withCredentials = init === undefined || init === null ? false : !!init.withCredentials;
      super();
      let u;
      try {
        u = new URL(text, baseURL());
      } catch (e) {
        throw fail(`Failed to construct 'EventSource': Cannot open an EventSource to '${text}'. The URL is invalid.`, 'SyntaxError');
      }
      const st = {
        url: u.href, withCredentials, readyState: CONNECTING, lastEventId: '', retry: DEFAULT_RETRY,
        origin: u.origin, id: 0, gen: 0, timer: 0,
      };
      STATE.set(this, st);
      connect(this, st);
    }
    get url() { return brand(this).url; }
    get withCredentials() { return brand(this).withCredentials; }
    get readyState() { return brand(this).readyState; }
    close() {
      const st = brand(this);
      stop(st);
      st.readyState = CLOSED;
    }
  }
  for (const name of ['url', 'withCredentials', 'readyState', 'close']) {
    const d = Object.getOwnPropertyDescriptor(EventSource.prototype, name);
    d.enumerable = true;
    Object.defineProperty(EventSource.prototype, name, d);
  }
  for (const [name, value] of [['CONNECTING', CONNECTING], ['OPEN', OPEN], ['CLOSED', CLOSED]]) {
    Object.defineProperty(EventSource, name, { value, enumerable: true });
    Object.defineProperty(EventSource.prototype, name, { value, enumerable: true });
  }
  for (const name of ['open', 'message', 'error']) handler(EventSource.prototype, name);
  Object.defineProperty(EventSource.prototype, Symbol.toStringTag, { value: 'EventSource', configurable: true });
  global('EventSource', EventSource);

  // Aborts the current request and any pending reconnection.
  function stop(st) {
    st.gen++;
    if (st.id) N.netStreamAbort(st.id);
    st.id = 0;
    if (st.timer) {
      clearTimer.call(G, st.timer);
      st.timer = 0;
    }
  }

  // Starts a request (the first one, or a reconnection).
  function connect(es, st) {
    const gen = ++st.gen;
    const headers = ['accept', 'text/event-stream'];
    if (st.lastEventId !== '') headers.push('last-event-id', st.lastEventId);
    st.id = N.netStream('GET', st.url, headers, null, 'cors', st.withCredentials ? 'include' : 'same-origin',
      'no-store', (kind, a, b) => streamEvent(es, st, gen, kind, a, b), 'events', st.lastEventId);
  }

  // "Fail the connection".
  function failConnection(es, st, why) {
    stop(st);
    if (why) logError(why);
    if (st.readyState === CLOSED) return;
    st.readyState = CLOSED;
    fire(es, new Event('error'));
  }

  // "Reestablish the connection".
  function reestablish(es, st) {
    stop(st);
    if (st.readyState === CLOSED) return;
    st.readyState = CONNECTING;
    fire(es, new Event('error'));
    if (st.readyState !== CONNECTING) return;
    const gen = st.gen;
    st.timer = setTimer.call(G, () => {
      st.timer = 0;
      if (gen !== st.gen || st.readyState !== CONNECTING) return;
      connect(es, st);
    }, st.retry);
  }

  function streamEvent(es, st, gen, kind, a, b) {
    if (gen !== st.gen) return; // closed or replaced meanwhile
    switch (kind) {
      case 'head': {
        if (a.status !== 200) {
          failConnection(es, st, `EventSource's response has a status (${a.status}) that is not 200. Aborting the connection.`);
          return;
        }
        if (!isEventStream(a.headers)) {
          failConnection(es, st, `EventSource's response has a MIME type ("${contentType(a.headers)}") that is not "text/event-stream". Aborting the connection.`);
          return;
        }
        st.origin = originOf(a.url || st.url);
        // "Announce the connection".
        if (st.readyState === CLOSED) return;
        st.readyState = OPEN;
        fire(es, new Event('open'));
        return;
      }
      case 'events': {
        try {
          for (const item of a) {
            if (typeof item === 'number') {
              st.retry = item;
            } else if (typeof item === 'string') {
              st.lastEventId = item;
            } else {
              st.lastEventId = item[2];
              if (st.readyState === CLOSED) continue;
              fire(es, new G.MessageEvent(item[0], { data: item[1], origin: st.origin, lastEventId: item[2] }));
            }
          }
        } finally {
          if (gen === st.gen && st.id) N.netStreamAck(st.id, b);
        }
        return;
      }
      case 'error':
        st.id = 0;
        // Blocked (CORS, the request policy): trying again is futile.
        if (b) {
          failConnection(es, st, `EventSource cannot load '${st.url}': ${a}`);
          return;
        }
        if (st.readyState === CONNECTING) logError(`EventSource cannot connect to '${st.url}': ${a}`);
        reestablish(es, st);
        return;
      case 'end':
        st.id = 0;
        reestablish(es, st);
        return;
      default:
    }
  }
})
