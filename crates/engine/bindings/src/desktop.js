// What a page may learn from the desktop: the colour of a pixel the user
// picks (EyeDropper, https://wicg.github.io/eyedropper-api/) and whether
// the user is there (IdleDetector, https://wicg.github.io/idle-detection/).
// The browser does both (desktop.rs). Loaded at the first use.
(function (N) {
  'use strict';
  const G = globalThis;
  const expose = (name, C) => {
    for (const [o, names] of [[C.prototype, Object.getOwnPropertyNames(C.prototype)], [C, ['requestPermission']]]) {
      for (const k of names) {
        const d = Object.getOwnPropertyDescriptor(o, k);
        if (d && k !== 'constructor') Object.defineProperty(o, k, Object.assign(d, { enumerable: true }));
      }
    }
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };
  const slots = new WeakMap();
  const of = (o) => {
    const s = slots.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  // The members of an options dictionary: `signal` and another one.
  const optionsOf = (o, where) => {
    if (o === undefined || o === null) return {};
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError(`${where}: The provided value is not an object.`);
    const { signal } = o;
    if (signal !== undefined && !(signal instanceof AbortSignal)) {
      throw new TypeError(`${where}: Failed to read the 'signal' property: Failed to convert value to 'AbortSignal'.`);
    }
    return { signal, o };
  };

  // ------------------------------------------------------------ EyeDropper
  let picking = false;
  class EyeDropper {
    constructor() { slots.set(this, {}); }
    open(options = {}) {
      return new Promise((resolve, reject) => {
        of(this);
        const where = "Failed to execute 'open' on 'EyeDropper'";
        const { signal } = optionsOf(options, where);
        if (!N.fullyActive()) throw new DOMException(`${where}: The document is not active.`, 'InvalidStateError');
        if (!N.activation(false)) throw new DOMException(`${where}: EyeDropper::open() requires user gesture.`, 'NotAllowedError');
        if (picking) throw new DOMException(`${where}: EyeDropper is already open.`, 'InvalidStateError');
        if (signal && signal.aborted) throw signal.reason;
        const canceled = () => reject(new DOMException('The user canceled the selection.', 'AbortError'));
        const aborted = () => {
          picking = false;
          N.eyeDropperStop();
          reject(signal.reason);
        };
        picking = true;
        const sent = N.eyeDropper((color) => {
          if (signal) signal.removeEventListener('abort', aborted);
          picking = false;
          if (typeof color === 'string') resolve({ sRGBHex: color });
          else canceled();
        });
        if (!sent) { picking = false; canceled(); return; }
        if (signal) signal.addEventListener('abort', aborted);
      });
    }
  }
  expose('EyeDropper', EyeDropper);

  // ------------------------------------------------------------ IdleDetector
  const MIN_THRESHOLD = 60000;
  const running = new Map(); // The browser's number → detector.
  class IdleDetector extends EventTarget {
    constructor() {
      super();
      slots.set(this, { state: 'stopped', id: 0, user: null, screen: null });
    }
    get userState() { return of(this).user; }
    get screenState() { return of(this).screen; }
    static requestPermission() {
      return new Promise((resolve, reject) => {
        if (!N.activation(false)) {
          throw new DOMException("Failed to execute 'requestPermission' on 'IdleDetector': Must be handling a user gesture to show a permission request.", 'NotAllowedError');
        }
        if (!N.request('permission', 'idle-detection', resolve)) resolve('denied');
      });
    }
    start(options = {}) {
      return new Promise((resolve, reject) => {
        const s = of(this);
        const where = "Failed to execute 'start' on 'IdleDetector'";
        const { signal, o } = optionsOf(options, where);
        let threshold = MIN_THRESHOLD;
        if (o && o.threshold !== undefined) {
          threshold = Math.trunc(Number(o.threshold));
          if (!(threshold >= 0 && threshold <= Number.MAX_SAFE_INTEGER)) throw new TypeError(`${where}: Failed to read the 'threshold' property from 'IdleOptions': Value is outside the 'unsigned long long' value range.`);
          if (threshold < MIN_THRESHOLD) throw new TypeError(`${where}: Minimum threshold is 1 minute.`);
        }
        if (!N.fullyActive()) throw new DOMException(`${where}: The document is not active.`, 'InvalidStateError');
        if (!N.policyAllowed(G.document, "idle-detection")) throw new DOMException(`${where}: Access to the feature "idle-detection" is disallowed by permissions policy.`, 'NotAllowedError');
        if (s.state !== 'stopped') throw new DOMException(`${where}: Idle detector is already started.`, 'InvalidStateError');
        if (signal && signal.aborted) throw signal.reason;
        if (N.permission('idle-detection') !== 'granted') throw new DOMException(`${where}: Idle detection permission denied`, 'NotAllowedError');
        const stop = () => {
          running.delete(s.id);
          N.idleStop(s.id);
          Object.assign(s, { state: 'stopped', user: null, screen: null });
        };
        Object.assign(s, {
          state: 'starting',
          id: N.idleWatch(threshold / 1000),
          answer: (known) => {
            if (known) { s.state = 'started'; resolve(); return; }
            stop();
            if (signal) signal.removeEventListener('abort', aborted);
            reject(new DOMException(`${where}: Idle detection is not available`, 'NotAllowedError'));
          },
        });
        const aborted = () => {
          stop();
          reject(signal.reason);
        };
        running.set(s.id, this);
        if (signal) signal.addEventListener('abort', aborted, { once: true });
      });
    }
  }
  {
    const listeners = new WeakMap();
    Object.defineProperty(IdleDetector.prototype, 'onchange', {
      get() { of(this); return listeners.has(this) ? listeners.get(this).f : null; },
      set(f) {
        of(this);
        const old = listeners.get(this);
        if (old) this.removeEventListener('change', old.l);
        listeners.delete(this);
        if (typeof f !== 'function') return;
        const l = function (e) { return f.call(this, e); };
        listeners.set(this, { f, l });
        this.addEventListener('change', l);
      },
      configurable: true,
    });
  }
  expose('IdleDetector', IdleDetector);
  // From the browser: (id, known, idle, locked).
  N.registerHook('idle', (id, known, idle, locked) => {
    const detector = running.get(id);
    if (!detector) return;
    const s = slots.get(detector);
    if (known) Object.assign(s, { user: idle ? 'idle' : 'active', screen: locked ? 'locked' : 'unlocked' });
    if (s.state === 'starting' || !known) s.answer(known);
    if (known) detector.dispatchEvent(new Event('change'));
  });
})
