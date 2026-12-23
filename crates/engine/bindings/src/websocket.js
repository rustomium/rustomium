// The WebSockets API (see websocket.rs): `WebSocket` and `CloseEvent`, in
// window and worker realms. The natives `N` start, feed and close the
// embedder's connection; its events arrive through `N.hook` as tasks.
//
// Spec: https://websockets.spec.whatwg.org/
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (msg, name) => new DOMException(msg, name);
  const fire = (target, ev) => N.dispatch(target, N.trusted(ev) || ev);

  const CONNECTING = 0, OPEN = 1, CLOSING = 2, CLOSED = 3;
  // Must match websocket.rs.
  const MAX_MESSAGE = 32 * 1024 * 1024;
  const MAX_BUFFERED = 64 * 1024 * 1024;

  const utf8Length = (s) => {
    let n = 0;
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      if (c < 0x80) n += 1;
      else if (c < 0x800) n += 2;
      else if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length && (s.charCodeAt(i + 1) & 0xfc00) === 0xdc00) { n += 4; i++; }
      else n += 3;
    }
    return n;
  };
  // USVString conversion: lone surrogates become U+FFFD.
  const usv = (v) => {
    const s = String(v);
    return typeof s.toWellFormed === 'function' ? s.toWellFormed() : s;
  };

  // ------------------------------------------------------------ CloseEvent

  class CloseEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'CloseEvent': 1 argument required, but only 0 present.");
      init = init || {};
      super(type, init);
      const code = init.code === undefined ? 0 : Number(init.code) & 0xffff;
      Object.defineProperty(this, '__closeFields', {
        value: { wasClean: !!init.wasClean, code, reason: init.reason === undefined ? '' : usv(init.reason) },
      });
    }
    get wasClean() { return this.__closeFields.wasClean; }
    get code() { return this.__closeFields.code; }
    get reason() { return this.__closeFields.reason; }
  }
  tag(CloseEvent, 'CloseEvent');
  global('CloseEvent', CloseEvent);

  // ------------------------------------------------------------ WebSocket

  const STATE = new WeakMap();
  const SOCKETS = new Map();
  const brand = (o) => {
    const s = STATE.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };

  const baseURL = () => {
    try { if (G.document) return G.document.baseURI; } catch (e) { /* no document */ }
    try { return G.location.href; } catch (e) { return undefined; }
  };
  // The document's (or worker's) own URL, not its base URL.
  const secureDocument = () => {
    try { return G.location.protocol === 'https:'; } catch (e) { return false; }
  };

  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  function handler(P, name) {
    const slot = new WeakMap();
    def(P, 'on' + name, {
      get() { const h = slot.get(this); return h ? h.fn : null; },
      set(v) {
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

  class WebSocket extends EventTarget {
    constructor(url, protocols) {
      if (!new.target) throw new TypeError("Failed to construct 'WebSocket': Please use the 'new' operator, this DOM object constructor cannot be called as a function.");
      if (arguments.length < 1) throw new TypeError("Failed to construct 'WebSocket': 1 argument required, but only 0 present.");
      super();
      const text = usv(url);
      let u;
      try {
        u = new URL(text, baseURL());
      } catch (e) {
        throw fail(`Failed to construct 'WebSocket': The URL '${text}' is invalid.`, 'SyntaxError');
      }
      if (u.protocol === 'http:') u.protocol = 'ws:';
      else if (u.protocol === 'https:') u.protocol = 'wss:';
      if (u.protocol !== 'ws:' && u.protocol !== 'wss:') {
        throw fail(`Failed to construct 'WebSocket': The URL's scheme must be either 'http', 'https', 'ws', or 'wss'. '${u.protocol.slice(0, -1)}' is not allowed.`, 'SyntaxError');
      }
      if (u.href.includes('#')) {
        throw fail(`Failed to construct 'WebSocket': The URL contains a fragment identifier ('${u.hash}'). Fragment identifiers are not allowed in WebSocket URLs.`, 'SyntaxError');
      }
      let list = [];
      if (protocols !== undefined) {
        if (protocols !== null && typeof protocols === 'object' && typeof protocols[Symbol.iterator] === 'function') {
          list = Array.from(protocols, usv);
        } else {
          list = [usv(protocols)];
        }
      }
      const token = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
      const seen = new Set();
      for (const p of list) {
        if (!token.test(p)) throw fail(`Failed to construct 'WebSocket': The subprotocol '${p}' is invalid.`, 'SyntaxError');
        if (seen.has(p)) throw fail(`Failed to construct 'WebSocket': The subprotocol '${p}' is duplicated.`, 'SyntaxError');
        seen.add(p);
      }
      const st = {
        url: u.href, origin: u.origin, readyState: CONNECTING, buffered: 0, protocol: '', extensions: '',
        binaryType: 'blob', queue: [], reading: false, id: 0,
      };
      STATE.set(this, st);
      // (A policy may refuse the URL, or make it a secure one.)
      const id = N.open(u.href, list, secureDocument());
      if (id === null) {
        throw fail(`Failed to construct 'WebSocket': An insecure WebSocket connection may not be initiated from a page loaded over HTTPS.`, 'SecurityError');
      }
      st.id = id;
      SOCKETS.set(st.id, this);
    }
    get url() { return brand(this).url; }
    get readyState() { return brand(this).readyState; }
    get bufferedAmount() { return brand(this).buffered; }
    get extensions() { return brand(this).extensions; }
    get protocol() { return brand(this).protocol; }
    get binaryType() { return brand(this).binaryType; }
    set binaryType(v) {
      const st = brand(this);
      const s = String(v);
      // An invalid enum value is ignored.
      if (s === 'blob' || s === 'arraybuffer') st.binaryType = s;
    }
    send(data) {
      const st = brand(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'send' on 'WebSocket': 1 argument required, but only 0 present.");
      if (st.readyState === CONNECTING) throw fail("Failed to execute 'send' on 'WebSocket': Still in CONNECTING state.", 'InvalidStateError');
      let item, size;
      if (typeof G.Blob === 'function' && data instanceof G.Blob) {
        item = data; size = data.size;
      } else if (data instanceof ArrayBuffer) {
        item = data.slice(0); size = item.byteLength;
      } else if (ArrayBuffer.isView(data)) {
        item = data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength); size = item.byteLength;
      } else {
        item = usv(data); size = utf8Length(item);
      }
      // Closing or closed: only the buffered amount grows.
      st.buffered += size;
      if (st.readyState !== OPEN) return;
      if (size > MAX_MESSAGE || st.buffered > MAX_BUFFERED) {
        // The buffer is full: close the connection.
        st.readyState = CLOSING;
        st.queue.length = 0;
        N.fail(st.id, 'the WebSocket send buffer is full');
        return;
      }
      st.queue.push(item);
      flush(st);
    }
    close(code, reason) {
      const st = brand(this);
      if (code !== undefined) {
        // [Clamp] unsigned short.
        let n = Number(code);
        n = Number.isNaN(n) ? 0 : Math.min(Math.max(Math.round(n), 0), 65535);
        if (n !== 1000 && !(n >= 3000 && n <= 4999)) {
          throw fail(`Failed to execute 'close' on 'WebSocket': The close code must be either 1000, or between 3000 and 4999. ${n} is neither.`, 'InvalidAccessError');
        }
        code = n;
      }
      let text = '';
      if (reason !== undefined) {
        text = usv(reason);
        if (utf8Length(text) > 123) {
          throw fail("Failed to execute 'close' on 'WebSocket': The close reason must not be greater than 123 UTF-8 bytes.", 'SyntaxError');
        }
      }
      if (st.readyState === CLOSING || st.readyState === CLOSED) return;
      const wasConnecting = st.readyState === CONNECTING;
      st.readyState = CLOSING;
      if (wasConnecting) {
        // Fail the connection: error and close (1006) follow.
        N.close(st.id, undefined, '');
        return;
      }
      // Messages still queued (Blobs being read) go first.
      st.closeAfter = { code, text };
      flush(st);
    }
  }
  for (const [name, value] of [['CONNECTING', CONNECTING], ['OPEN', OPEN], ['CLOSING', CLOSING], ['CLOSED', CLOSED]]) {
    Object.defineProperty(WebSocket, name, { value, enumerable: true });
    Object.defineProperty(WebSocket.prototype, name, { value, enumerable: true });
  }
  for (const name of ['open', 'message', 'error', 'close']) handler(WebSocket.prototype, name);
  tag(WebSocket, 'WebSocket');
  global('WebSocket', WebSocket);

  // Sends queued messages in order; a Blob is read first (the messages
  // after it wait).
  function flush(st) {
    while (st.queue.length && !st.reading) {
      const item = st.queue[0];
      if (typeof G.Blob === 'function' && item instanceof G.Blob) {
        st.reading = true;
        item.arrayBuffer().then((buffer) => {
          st.reading = false;
          st.queue[0] = buffer;
          flush(st);
        }, () => {
          st.reading = false;
          st.queue.shift();
          flush(st);
        });
        return;
      }
      st.queue.shift();
      if (st.readyState === OPEN || (st.readyState === CLOSING && st.closeAfter)) N.send(st.id, item);
    }
    if (!st.queue.length && !st.reading && st.closeAfter) {
      const { code, text } = st.closeAfter;
      st.closeAfter = null;
      N.close(st.id, code, code === undefined ? '' : text);
    }
  }

  N.hook(function deliver(kind, id, a, b, c, d) {
    const ws = SOCKETS.get(id);
    if (!ws) return;
    const st = STATE.get(ws);
    switch (kind) {
      case 'open':
        if (st.readyState !== CONNECTING) return;
        st.readyState = OPEN;
        st.protocol = a;
        st.extensions = b;
        fire(ws, new Event('open'));
        return;
      case 'message': {
        try {
          if (st.readyState !== OPEN) return;
          let data = a;
          if (typeof a !== 'string' && st.binaryType === 'blob' && typeof G.Blob === 'function') data = new G.Blob([a]);
          fire(ws, new G.MessageEvent('message', { data, origin: st.origin }));
        } finally {
          N.ack(id, b);
        }
        return;
      }
      case 'sent':
        st.buffered = Math.max(0, st.buffered - a);
        return;
      case 'close': {
        SOCKETS.delete(id);
        st.readyState = CLOSED;
        if (d !== null) {
          if (G.console && typeof G.console.error === 'function') {
            G.console.error(`WebSocket connection to '${st.url}' failed: ${d}`);
          }
          fire(ws, new Event('error'));
        }
        fire(ws, new CloseEvent('close', { wasClean: !!c, code: a, reason: b }));
        return;
      }
      default:
    }
  });
})
