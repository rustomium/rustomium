// The host bridge (see host_bridge.rs): a namespaced global through which
// page JavaScript calls functions of the embedding application and
// exchanges messages with it. Installed only when the embedder asks for
// it, in the main window realm, before any page script runs. Receives the
// natives as `N` and the global's name as `NAME`.
(function (N, NAME) {
  'use strict';
  const G = globalThis;
  // Captured before page scripts run, so pages cannot redirect them.
  const stringify = JSON.stringify;
  const parse = JSON.parse;
  const P = Promise;
  const then = P.prototype.then;
  const resolved = (v) => P.resolve(v);
  const apply = Reflect.apply;
  const geval = G.eval;
  const Target = G.EventTarget;
  const MsgEvent = G.MessageEvent;
  const pending = new Map();
  const mapGet = Map.prototype.get;
  const mapSet = Map.prototype.set;
  const mapDelete = Map.prototype.delete;
  let nextId = 1;

  const toJson = (v) => {
    const s = stringify(v);
    return s === undefined ? 'null' : s;
  };
  const errorText = (e) => {
    try {
      if (e instanceof Error) return e.name + ': ' + e.message;
      return String(e);
    } catch (_) {
      return 'Error';
    }
  };

  function invoke(name, args) {
    return new P((resolve, reject) => {
      let json;
      try {
        json = toJson(args === undefined ? null : args);
      } catch (e) {
        reject(e);
        return;
      }
      const id = nextId++;
      apply(mapSet, pending, [id, [resolve, reject]]);
      if (!N.call('invoke', id, String(name), json)) {
        apply(mapDelete, pending, [id]);
        reject(new Error('The host refused the call to "' + String(name) + '"'));
      }
    });
  }

  function postMessage(data) {
    if (!N.call('message', 0, toJson(data === undefined ? null : data), '')) {
      throw new Error('The host refused the message');
    }
  }

  const target = new Target();
  let handler = null;
  const api = {};

  N.setHook('hostReply', (id, ok, payload) => {
    const p = apply(mapGet, pending, [id]);
    if (!p) return false;
    apply(mapDelete, pending, [id]);
    if (!ok) {
      p[1](new Error(String(payload)));
      return true;
    }
    let value;
    try {
      value = parse(payload);
    } catch (e) {
      p[1](e);
      return true;
    }
    p[0](value);
    return true;
  });

  N.setHook('hostMessage', (payload) => {
    let data;
    try {
      data = parse(payload);
    } catch (_) {
      return false;
    }
    const event = new MsgEvent('message', { data });
    target.dispatchEvent(event);
    if (typeof handler === 'function') {
      try {
        apply(handler, api, [event]);
      } catch (e) {
        P.reject(e); // reported as an unhandled rejection
      }
    }
    return true;
  });

  N.setHook('hostEval', (id, source) => {
    let value;
    try {
      value = geval(String(source));
    } catch (e) {
      N.call('eval', id, false, errorText(e));
      return true;
    }
    apply(then, resolved(value), [
      (v) => {
        let json;
        try {
          json = toJson(v);
        } catch (e) {
          N.call('eval', id, false, errorText(e));
          return;
        }
        N.call('eval', id, true, json);
      },
      (e) => N.call('eval', id, false, errorText(e)),
    ]);
    return true;
  });

  const method = (name, value) =>
    Object.defineProperty(api, name, { value, enumerable: true, writable: false, configurable: false });
  method('invoke', invoke);
  method('postMessage', postMessage);
  method('addEventListener', (type, listener, options) => target.addEventListener(type, listener, options));
  method('removeEventListener', (type, listener, options) =>
    target.removeEventListener(type, listener, options),
  );
  Object.defineProperty(api, 'onmessage', {
    get: () => handler,
    set: (f) => {
      handler = typeof f === 'function' ? f : null;
    },
    enumerable: true,
    configurable: false,
  });
  Object.preventExtensions(api);
  Object.defineProperty(G, NAME, { value: api, writable: false, enumerable: false, configurable: false });
});
