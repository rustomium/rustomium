// Web Locks (https://w3c.github.io/web-locks/): navigator.locks,
// LockManager and Lock, in windows and workers. The lock manager is the
// storage service's (see locks.rs): locks are shared by every tab, frame
// and worker of the origin, in any process.
(function (N) {
  'use strict';
  const G = globalThis;
  const NavProto = G.Navigator ? G.Navigator.prototype : null;
  if (!NavProto) return;
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));

  // ------------------------------------------------------------ Lock
  const L = new WeakMap();
  const lockSlot = (o) => {
    const s = L.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  class Lock {
    constructor(token) { if (token !== TOKEN) illegal(); }
    get name() { return lockSlot(this).name; }
    get mode() { return lockSlot(this).mode; }
  }
  def(Lock.prototype, 'name', { get: Object.getOwnPropertyDescriptor(Lock.prototype, 'name').get });
  def(Lock.prototype, 'mode', { get: Object.getOwnPropertyDescriptor(Lock.prototype, 'mode').get });
  Object.defineProperty(Lock.prototype, Symbol.toStringTag, { value: 'Lock', configurable: true });

  // ------------------------------------------------------------ requests
  // This environment's id (`clientId` in query()).
  let clientId = null;
  const myClientId = () => {
    if (clientId === null) {
      const h = (n) => n.toString(16).padStart(8, '0');
      clientId = `${h(N.nextId())}-${h(Math.floor(Math.random() * 0xffffffff))}-${h(Math.floor(Math.random() * 0xffffffff))}`;
    }
    return clientId;
  };
  // Requests in flight, by id: { onGranted, onNotAvailable, onStolen } or
  // the resolver of a query.
  const pending = new Map();
  N.registerHook(function locksEvent(kind, id, held, queued) {
    const r = pending.get(id);
    if (!r) return;
    switch (kind) {
      case 'granted':
        r.granted();
        break;
      case 'notAvailable':
        pending.delete(id);
        r.notAvailable();
        break;
      case 'stolen':
        pending.delete(id);
        r.stolen();
        break;
      case 'snapshot':
        pending.delete(id);
        r(held, queued);
        break;
      default:
        break;
    }
  });

  // Names travel as UTF-8: lone surrogates (and the escape character)
  // are escaped so that every name keeps its identity.
  const encodeName = (name) => {
    let out = '';
    for (let i = 0; i < name.length; i++) {
      const c = name.charCodeAt(i);
      if (c === 0x5c) {
        out += '\\\\';
      } else if (c >= 0xd800 && c <= 0xdbff && i + 1 < name.length && (name.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
        out += name[i] + name[i + 1];
        i++;
      } else if (c >= 0xd800 && c <= 0xdfff) {
        out += '\\u' + c.toString(16).padStart(4, '0');
      } else {
        out += name[i];
      }
    }
    return out;
  };
  const decodeName = (name) => {
    if (name.indexOf('\\') < 0) return name;
    let out = '';
    for (let i = 0; i < name.length; i++) {
      if (name[i] !== '\\') {
        out += name[i];
      } else if (name[i + 1] === 'u') {
        out += String.fromCharCode(parseInt(name.slice(i + 2, i + 6), 16));
        i += 5;
      } else {
        out += '\\';
        i++;
      }
    }
    return out;
  };
  const domError = (msg, name) => new DOMException(msg, name);
  const PREFIX = "Failed to execute 'request' on 'LockManager': ";
  // The environment's origin (`null`: opaque or no storage).
  const origin = () => N.origin();
  // A document that is not fully active (or a worker that is closing)
  // gets no locks.
  const fullyActive = () => (typeof G.document === 'object' && G.document !== null ? N.fullyActive() : true);

  // ------------------------------------------------------------ LockManager
  const managers = new WeakSet();
  class LockManager {
    constructor(token) {
      if (token !== TOKEN) illegal();
      managers.add(this);
    }
    // https://w3c.github.io/web-locks/#dom-lockmanager-request
    request(name, optionsOrCallback, maybeCallback) {
      if (!managers.has(this)) return Promise.reject(new TypeError('Illegal invocation'));
      try {
        if (arguments.length < 2) {
          throw new TypeError(`${PREFIX}2 arguments required, but only ${arguments.length} present.`);
        }
        const lockName = `${name}`;
        let options;
        let callback;
        if (arguments.length === 2) {
          options = {};
          callback = optionsOrCallback;
        } else {
          options = optionsOrCallback;
          callback = maybeCallback;
        }
        // LockOptions (members in lexicographic order).
        if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
          throw new TypeError(`${PREFIX}The provided value is not of type 'LockOptions'.`);
        }
        const o = options == null ? {} : options;
        const ifAvailable = !!o.ifAvailable;
        const modeValue = o.mode === undefined ? 'exclusive' : String(o.mode);
        if (modeValue !== 'exclusive' && modeValue !== 'shared') {
          throw new TypeError(`${PREFIX}The provided value '${modeValue}' is not a valid enum value of type LockMode.`);
        }
        const signal = o.signal;
        if (signal !== undefined && !(signal instanceof AbortSignal)) {
          throw new TypeError(`${PREFIX}member signal is not of type AbortSignal.`);
        }
        const steal = !!o.steal;
        if (typeof callback !== 'function') {
          throw new TypeError(`${PREFIX}The callback provided as parameter ${arguments.length === 2 ? 2 : 3} is not a function.`);
        }
        if (!fullyActive()) throw domError(`${PREFIX}The document is not fully active.`, 'InvalidStateError');
        const org = origin();
        if (org === 'null') throw domError(`${PREFIX}Access to the Locks API is denied in this context.`, 'SecurityError');
        if (lockName.startsWith('-')) throw domError(`${PREFIX}Names cannot start with '-'.`, 'NotSupportedError');
        if (steal && ifAvailable) throw domError(`${PREFIX}The 'steal' and 'ifAvailable' options cannot be used together.`, 'NotSupportedError');
        if (steal && modeValue !== 'exclusive') throw domError(`${PREFIX}The 'steal' option may only be used with 'exclusive' locks.`, 'NotSupportedError');
        if (signal !== undefined && (steal || ifAvailable)) {
          throw domError(`${PREFIX}The 'signal' option cannot be used with 'steal' or 'ifAvailable'.`, 'NotSupportedError');
        }
        if (signal !== undefined && signal.aborted) return Promise.reject(signal.reason);
        return new Promise((resolve, reject) => {
          const id = N.nextId();
          let state = 'pending';
          let onAbort = null;
          const settle = (fn, v) => {
            if (onAbort) signal.removeEventListener('abort', onAbort);
            fn(v);
          };
          // Runs the callback with the lock (or null); its result settles
          // the request's promise, and a held lock is released then.
          const run = (lock) => {
            let p;
            try {
              p = Promise.resolve(callback.call(undefined, lock));
            } catch (e) {
              p = Promise.reject(e);
            }
            p.then((v) => {
              if (lock) release();
              if (state !== 'stolen') settle(resolve, v);
            }, (e) => {
              if (lock) release();
              if (state !== 'stolen') settle(reject, e);
            });
          };
          const release = () => {
            if (state === 'held') {
              state = 'released';
              pending.delete(id);
              N.release(id);
            }
          };
          pending.set(id, {
            granted() {
              if (state !== 'pending') return;
              state = 'held';
              const lock = new Lock(TOKEN);
              L.set(lock, { name: lockName, mode: modeValue });
              run(lock);
            },
            notAvailable() {
              state = 'released';
              run(null);
            },
            stolen() {
              const was = state;
              state = 'stolen';
              if (was === 'held' || was === 'pending') {
                settle(reject, domError('The lock request was aborted: another request stole the lock.', 'AbortError'));
              }
            },
          });
          if (signal !== undefined) {
            onAbort = () => {
              if (state !== 'pending') return;
              state = 'released';
              pending.delete(id);
              N.release(id);
              settle(reject, signal.reason);
            };
            signal.addEventListener('abort', onAbort);
          }
          N.request(id, org, encodeName(lockName), modeValue === 'exclusive', ifAvailable, steal, myClientId());
        });
      } catch (e) {
        return Promise.reject(e);
      }
    }

    // https://w3c.github.io/web-locks/#dom-lockmanager-query
    query() {
      if (!managers.has(this)) return Promise.reject(new TypeError('Illegal invocation'));
      if (!fullyActive()) {
        return Promise.reject(domError("Failed to execute 'query' on 'LockManager': The document is not fully active.", 'InvalidStateError'));
      }
      const org = origin();
      if (org === 'null') {
        return Promise.reject(domError("Failed to execute 'query' on 'LockManager': Access to the Locks API is denied in this context.", 'SecurityError'));
      }
      return new Promise((resolve, reject) => {
        const id = N.nextId();
        const info = (list) => list.map((x) => ({ name: decodeName(x[0]), mode: x[1] ? 'exclusive' : 'shared', clientId: x[2] }));
        pending.set(id, (held, queued) => {
          if (held === null) {
            reject(domError("Failed to execute 'query' on 'LockManager': Access to the Locks API is denied in this context.", 'SecurityError'));
            return;
          }
          resolve({ held: info(held), pending: info(queued) });
        });
        N.query(id, org);
      });
    }
  }
  for (const k of ['request', 'query']) {
    const d = Object.getOwnPropertyDescriptor(LockManager.prototype, k);
    d.enumerable = true;
    Object.defineProperty(LockManager.prototype, k, d);
  }
  Object.defineProperty(LockManager.prototype.request, 'length', { value: 2 });
  Object.defineProperty(LockManager.prototype, Symbol.toStringTag, { value: 'LockManager', configurable: true });

  let manager = null;
  def(NavProto, 'locks', {
    get() {
      if (manager === null) manager = new LockManager(TOKEN);
      return manager;
    },
  });
  for (const [name, C] of [['Lock', Lock], ['LockManager', LockManager]]) {
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  }
})
