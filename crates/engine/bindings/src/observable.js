// Observables (https://wicg.github.io/observable/): Observable, Subscriber
// and EventTarget.when(). Loaded at the first use.
(function (N) {
  'use strict';
  const G = globalThis;
  const { AbortController, AbortSignal, Promise, RangeError, TypeError } = G;
  const [asyncIterator, iterator] = [Symbol.asyncIterator, Symbol.iterator];
  const TOKEN = {};
  const data = new WeakMap();
  const of = (o, C) => {
    const s = data.get(o);
    if (!s || !(o instanceof C)) throw new TypeError('Illegal invocation');
    return s;
  };
  const isObject = (v) => (typeof v === 'object' && v !== null) || typeof v === 'function';
  // (A worker has no document to be active.)
  const active = 'document' in G ? N.fullyActive : () => true;

  // ------------------------------------------------------------ conversions
  const need = (n, args, name, what = 'execute') => {
    if (args.length < n) {
      throw new TypeError(`Failed to ${what} '${name}'${what === 'execute' ? " on 'Observable'" : ''}: ${n} argument${n > 1 ? 's' : ''} required, but only ${args.length} present.`);
    }
  };
  const callback = (f, name) => {
    if (typeof f !== 'function') throw new TypeError(`Failed to execute '${name}' on 'Observable': parameter 1 is not of type 'Function'.`);
    return f;
  };
  // Callbacks `names` (in WebIDL's order) of a dictionary, or a function
  // for `next`.
  const observerOf = (v, names, name) => {
    if (typeof v === 'function') return { next: v };
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object') throw new TypeError(`Failed to execute '${name}' on 'Observable': The provided value is not of type '(Function or Object)'.`);
    const out = {};
    for (const k of names) {
      const f = v[k];
      if (f === undefined) continue;
      if (typeof f !== 'function') throw new TypeError(`Failed to execute '${name}' on 'Observable': Failed to read the '${k}' property: The provided value is not a function.`);
      out[k] = f;
    }
    return out;
  };
  const signalOf = (o, name) => {
    if (o === undefined || o === null) return null;
    if (!isObject(o)) throw new TypeError(`Failed to execute '${name}' on 'Observable': The provided value is not of type 'SubscribeOptions'.`);
    const { signal } = o;
    if (signal === undefined) return null;
    if (!(signal instanceof AbortSignal)) throw new TypeError(`Failed to execute '${name}' on 'Observable': Failed to read the 'signal' property from 'SubscribeOptions': Failed to convert value to 'AbortSignal'.`);
    return signal;
  };
  // (`unsigned long long`.)
  const count = (v) => {
    const n = Math.trunc(Number(v));
    if (!Number.isFinite(n)) return 0;
    const m = n % 2 ** 64;
    return m < 0 ? m + 2 ** 64 : m + 0;
  };
  // Calls a page's function; what it throws is reported.
  const run = (f, ...args) => {
    try {
      Reflect.apply(f, undefined, args);
    } catch (e) {
      N.report(e);
    }
  };

  // ------------------------------------------------------------ Subscriber
  class Subscriber {
    constructor() {
      if (arguments[0] !== TOKEN) throw new TypeError('Illegal constructor');
      // (observers: { next, error, complete } functions of ours.)
      data.set(this, { active: true, observers: [], teardowns: [], controller: new AbortController() });
    }
    get active() { return of(this, Subscriber).active; }
    get signal() { return of(this, Subscriber).controller.signal; }
    next(value) {
      const s = of(this, Subscriber);
      need(1, arguments, 'next');
      if (!s.active || !active()) return;
      for (const o of s.observers.slice()) o.next(value);
    }
    error(error) {
      const s = of(this, Subscriber);
      need(1, arguments, 'error');
      if (!active()) return;
      if (!s.active) { N.report(error); return; }
      close(s, error);
      for (const o of s.observers.slice()) o.error(error);
    }
    complete() {
      const s = of(this, Subscriber);
      if (!s.active || !active()) return;
      close(s);
      for (const o of s.observers.slice()) o.complete();
    }
    addTeardown(teardown) {
      const s = of(this, Subscriber);
      need(1, arguments, 'addTeardown');
      callback(teardown, 'addTeardown');
      if (!active()) return;
      if (s.active) s.teardowns.push(teardown);
      else run(teardown);
    }
  }
  // "Close a subscription".
  const close = (s, reason) => {
    if (!s.active) return;
    s.active = false;
    let thrown;
    try {
      s.controller.abort(reason);
    } catch (e) {
      thrown = { e };
    }
    while (s.teardowns.length > 0 && active()) run(s.teardowns.pop());
    // (An iterator that could not be closed.)
    if (thrown) throw thrown.e;
  };

  // ------------------------------------------------------------ Observable
  const nothing = () => {};
  class Observable {
    constructor(f) {
      need(1, arguments, 'Observable', 'construct');
      if (typeof f !== 'function') throw new TypeError("Failed to construct 'Observable': parameter 1 is not of type 'Function'.");
      data.set(this, { subscribe: (subscriber) => Reflect.apply(f, undefined, [subscriber]), subscriber: null });
    }
    static from(value) {
      need(1, arguments, 'from');
      return convert(value);
    }
    subscribe(observer = {}, options = {}) {
      const s = of(this, Observable);
      const o = observerOf(observer, ['complete', 'error', 'next'], 'subscribe');
      const signal = signalOf(options, 'subscribe');
      subscribe(s, {
        next: o.next ? (v) => run(o.next, v) : nothing,
        error: o.error ? (e) => run(o.error, e) : N.report,
        complete: o.complete ? () => run(o.complete) : nothing,
      }, signal);
    }

    // Operators that give an observable.
    takeUntil(value) {
      const s = of(this, Observable);
      need(1, arguments, 'takeUntil');
      const notifier = data.get(convert(value));
      return make((subscriber) => {
        const done = () => subscriber.complete();
        subscribe(notifier, { next: done, error: done, complete: nothing }, subscriber.signal);
        if (subscriber.active) subscribe(s, through(subscriber), subscriber.signal);
      });
    }
    map(mapper) {
      const s = of(this, Observable);
      need(1, arguments, 'map');
      callback(mapper, 'map');
      return operator(s, (subscriber) => {
        let i = 0;
        return { next: attempt(subscriber, (v) => mapper(v, i++), (v) => subscriber.next(v)) };
      });
    }
    filter(predicate) {
      const s = of(this, Observable);
      need(1, arguments, 'filter');
      callback(predicate, 'filter');
      return operator(s, (subscriber) => {
        let i = 0;
        return { next: attempt(subscriber, (v) => predicate(v, i++), (keep, v) => { if (keep) subscriber.next(v); }) };
      });
    }
    take(amount) {
      const s = of(this, Observable);
      need(1, arguments, 'take');
      const n = count(amount);
      return make((subscriber) => {
        let left = n;
        if (left === 0) { subscriber.complete(); return; }
        subscribe(s, Object.assign(through(subscriber), {
          next: (v) => {
            subscriber.next(v);
            left -= 1;
            if (left === 0) subscriber.complete();
          },
        }), subscriber.signal);
      });
    }
    drop(amount) {
      const s = of(this, Observable);
      need(1, arguments, 'drop');
      const n = count(amount);
      return operator(s, (subscriber) => {
        let left = n;
        return { next: (v) => { if (left > 0) left -= 1; else subscriber.next(v); } };
      });
    }
    flatMap(mapper) {
      const s = of(this, Observable);
      need(1, arguments, 'flatMap');
      callback(mapper, 'flatMap');
      return operator(s, (subscriber) => {
        let [i, over, busy] = [0, false, false];
        const queue = [];
        const next = attempt(subscriber, (v) => convert(mapper(v, i++)), (inner) => {
          subscribe(data.get(inner), Object.assign(through(subscriber), {
            complete: () => {
              if (queue.length > 0) { next(queue.shift()); return; }
              busy = false;
              if (over) subscriber.complete();
            },
          }), subscriber.signal);
        });
        return {
          next: (v) => {
            if (busy) { queue.push(v); return; }
            busy = true;
            next(v);
          },
          complete: () => {
            over = true;
            if (!busy) subscriber.complete();
          },
        };
      });
    }
    switchMap(mapper) {
      const s = of(this, Observable);
      need(1, arguments, 'switchMap');
      callback(mapper, 'switchMap');
      return operator(s, (subscriber) => {
        let [i, over, controller] = [0, false, null];
        const next = attempt(subscriber, (v) => convert(mapper(v, i++)), (inner) => {
          subscribe(data.get(inner), Object.assign(through(subscriber), {
            complete: () => {
              if (over) subscriber.complete();
              else controller = null;
            },
          }), AbortSignal.any([controller.signal, subscriber.signal]));
        });
        return {
          next: (v) => {
            if (controller) controller.abort();
            controller = new AbortController();
            next(v);
          },
          complete: () => {
            over = true;
            if (!controller) subscriber.complete();
          },
        };
      });
    }
    inspect(inspector = {}) {
      const s = of(this, Observable);
      const o = observerOf(inspector, ['abort', 'complete', 'error', 'next', 'subscribe'], 'inspect');
      return make((subscriber) => {
        if (o.subscribe) {
          try {
            Reflect.apply(o.subscribe, undefined, []);
          } catch (e) {
            subscriber.error(e);
            return;
          }
        }
        const { signal } = subscriber;
        const aborted = () => run(o.abort, signal.reason);
        const settled = () => { if (o.abort) N.offAbort(signal, aborted); };
        if (o.abort) N.onAbort(signal, aborted);
        // Calls the page's function, then goes on, unless it threw.
        const tap = (f, args, then) => {
          if (f) {
            try {
              Reflect.apply(f, undefined, args);
            } catch (e) {
              settled();
              subscriber.error(e);
              return;
            }
          }
          then();
        };
        subscribe(s, {
          next: (v) => tap(o.next, [v], () => subscriber.next(v)),
          error: (e) => { settled(); tap(o.error, [e], () => subscriber.error(e)); },
          complete: () => { settled(); tap(o.complete, [], () => subscriber.complete()); },
        }, signal);
      });
    }
    catch(f) {
      const s = of(this, Observable);
      need(1, arguments, 'catch');
      callback(f, 'catch');
      return operator(s, (subscriber) => ({
        error: attempt(subscriber, (e) => convert(f(e)), (inner) => subscribe(data.get(inner), through(subscriber), subscriber.signal)),
      }));
    }
    finally(f) {
      const s = of(this, Observable);
      need(1, arguments, 'finally');
      callback(f, 'finally');
      return make((subscriber) => {
        subscriber.addTeardown(f);
        subscribe(s, through(subscriber), subscriber.signal);
      });
    }

    // Operators that give a promise.
    toArray(options = {}) {
      return consume(this, 'toArray', options, ({ resolve }) => {
        const list = [];
        return { next: (v) => { list.push(v); }, complete: () => resolve(list) };
      });
    }
    forEach(f, options = {}) {
      return consume(this, 'forEach', options, ({ resolve, attempt }) => {
        let i = 0;
        return { next: (v) => { attempt(() => f(v, i++)); }, complete: () => resolve() };
      }, f, arguments);
    }
    every(f, options = {}) {
      return consume(this, 'every', options, ({ resolve, attempt, stop }) => {
        let i = 0;
        return { next: (v) => attempt(() => f(v, i++), (ok) => { if (!ok) { resolve(false); stop(); } }), complete: () => resolve(true) };
      }, f, arguments);
    }
    first(options = {}) {
      return consume(this, 'first', options, ({ resolve, reject, stop }) => ({
        next: (v) => { resolve(v); stop(); },
        complete: () => reject(new RangeError('No values in Observable')),
      }));
    }
    last(options = {}) {
      return consume(this, 'last', options, ({ resolve, reject }) => {
        let [any, last] = [false, undefined];
        return {
          next: (v) => { any = true; last = v; },
          complete: () => { if (any) resolve(last); else reject(new RangeError('No values in Observable')); },
        };
      });
    }
    find(f, options = {}) {
      return consume(this, 'find', options, ({ resolve, attempt, stop }) => {
        let i = 0;
        return { next: (v) => attempt(() => f(v, i++), (ok) => { if (ok) { resolve(v); stop(); } }), complete: () => resolve() };
      }, f, arguments);
    }
    some(f, options = {}) {
      return consume(this, 'some', options, ({ resolve, attempt, stop }) => {
        let i = 0;
        return { next: (v) => attempt(() => f(v, i++), (ok) => { if (ok) { resolve(true); stop(); } }), complete: () => resolve(false) };
      }, f, arguments);
    }
    reduce(f, initialValue = undefined, options = {}) {
      let [any, total] = [initialValue !== undefined, initialValue];
      return consume(this, 'reduce', options, ({ resolve, reject, attempt }) => {
        let i = 0;
        return {
          next: (v) => {
            if (any) attempt(() => f(total, v, i++), (r) => { total = r; });
            else { [any, total] = [true, v]; i += 1; }
          },
          complete: () => { if (any) resolve(total); else reject(new TypeError('Reduce of empty Observable with no initial value')); },
        };
      }, f, arguments);
    }
  }

  // An observable whose subscribers are given to our `f`.
  const make = (f) => {
    const o = new Observable(nothing);
    data.get(o).subscribe = f;
    return o;
  };
  // An observer that passes everything on.
  const through = (subscriber) => ({
    next: (v) => subscriber.next(v),
    error: (e) => subscriber.error(e),
    complete: () => subscriber.complete(),
  });
  // An observable that follows `source`; `f` gives the steps that differ.
  const operator = (source, f) => make((subscriber) => {
    subscribe(source, Object.assign(through(subscriber), f(subscriber)), subscriber.signal);
  });
  // `f` and then `then` with its result; what `f` throws ends the
  // subscription.
  const attempt = (subscriber, f, then) => (v) => {
    let r;
    try {
      r = f(v);
    } catch (e) {
      subscriber.error(e);
      return;
    }
    then(r, v);
  };
  // A promise for what `steps` makes of the values of `source`.
  // (Only those with a function of the page or that stop early need a
  // signal of their own.)
  const consume = (source, name, options, steps, f, args) => {
    let resolve;
    let reject;
    const promise = new Promise((a, b) => { [resolve, reject] = [a, b]; });
    try {
      const s = of(source, Observable);
      if (args) {
        need(1, args, name);
        callback(f, name);
      }
      let signal = signalOf(options, name);
      const own = new AbortController();
      if (!signal) signal = own.signal;
      else if (args || name === 'first') signal = AbortSignal.any([own.signal, signal]);
      if (signal.aborted) {
        reject(signal.reason);
        return promise;
      }
      N.onAbort(signal, () => reject(signal.reason));
      const attempt = (g, then = nothing) => {
        let r;
        try {
          r = g();
        } catch (e) {
          reject(e);
          own.abort(e);
          return;
        }
        then(r);
      };
      subscribe(s, Object.assign({ error: reject }, steps({ resolve, reject, attempt, stop: () => own.abort() })), signal);
    } catch (e) {
      reject(e);
    }
    return promise;
  };

  // "Subscribe to an Observable": `s` its state, `observer` functions of
  // ours.
  const subscribe = (s, observer, signal) => {
    if (!active()) return;
    // (One producer for all observers.)
    const running = s.subscriber && data.get(s.subscriber).active;
    const subscriber = running ? s.subscriber : new Subscriber(TOKEN);
    const u = data.get(subscriber);
    if (running && signal && signal.aborted) return;
    u.observers.push(observer);
    s.subscriber = subscriber;
    if (signal && signal.aborted) {
      close(u, signal.reason);
    } else if (signal) {
      N.onAbort(signal, () => {
        if (!u.active) return;
        u.observers = u.observers.filter((o) => o !== observer);
        if (u.observers.length === 0) close(u, signal.reason);
      });
    }
    if (running) return;
    try {
      s.subscribe(subscriber);
    } catch (e) {
      subscriber.error(e);
    }
  };

  // ------------------------------------------------------------ conversion
  const method = (o, name) => {
    const f = o[name];
    if (f === undefined || f === null) return undefined;
    if (typeof f !== 'function') throw new TypeError(`${String(name)} is not a function`);
    return f;
  };
  // (GetIteratorFromMethod.)
  // (`late`: an error of the getter of next() comes with the first call.)
  const open = (value, f, late) => {
    if (!f) throw new TypeError('The value is not iterable');
    const it = Reflect.apply(f, value, []);
    if (!isObject(it)) throw new TypeError('The iterator is not an Object');
    try {
      return { it, next: it.next };
    } catch (e) {
      if (!late) throw e;
      return { it, failed: { e } };
    }
  };
  // Calls return(); its result, if it has one.
  const finish = (it, reason) => {
    const f = method(it, 'return');
    return f && { result: Reflect.apply(f, it, [reason]) };
  };
  const checked = (r) => {
    if (!isObject(r)) throw new TypeError('The result of return() is not an Object');
  };
  const convert = (value) => {
    if (!isObject(value)) throw new TypeError("Failed to convert value to 'Observable'.");
    if (value instanceof Observable && data.has(value)) return value;
    if (method(value, asyncIterator)) return make((subscriber) => iterateAsync(value, subscriber));
    if (method(value, iterator)) return make((subscriber) => iterate(value, subscriber));
    if (N.isPromise(value)) {
      return make((subscriber) => {
        Promise.prototype.then.call(value, (v) => {
          subscriber.next(v);
          subscriber.complete();
        }, (e) => subscriber.error(e));
      });
    }
    throw new TypeError("Failed to convert value to 'Observable'.");
  };
  const iterate = (value, subscriber) => {
    const { signal } = subscriber;
    if (signal.aborted) return;
    const { it, next } = open(value, method(value, iterator));
    if (signal.aborted) return;
    let done = false;
    N.onAbort(signal, () => {
      if (done) return;
      done = true;
      const r = finish(it, signal.reason);
      if (r) checked(r.result);
    });
    while (!done) {
      let v;
      try {
        const r = Reflect.apply(next, it, []);
        if (!isObject(r)) throw new TypeError('The iterator result is not an Object');
        if (r.done) done = true;
        else v = r.value;
      } catch (e) {
        done = true;
        subscriber.error(e);
        return;
      }
      if (done) { subscriber.complete(); return; }
      subscriber.next(v);
    }
  };
  const iterateAsync = (value, subscriber) => {
    const { signal } = subscriber;
    if (signal.aborted) return;
    const asynchronous = method(value, asyncIterator);
    const { it, next, failed } = open(value, asynchronous || method(value, iterator), true);
    if (signal.aborted) return;
    let done = false;
    N.onAbort(signal, () => {
      if (done) return;
      done = true;
      // (What it throws rejects a promise that nobody handles.)
      new Promise((resolve) => {
        const r = finish(it, signal.reason);
        resolve(r && Promise.resolve(r.result).then(checked));
      });
    });
    const fail = (e) => {
      done = true;
      subscriber.error(e);
    };
    const step = () => {
      if (signal.aborted) return;
      let result;
      try {
        if (failed) throw failed.e;
        result = Reflect.apply(next, it, []);
        if (!asynchronous) {
          const r = result;
          if (!isObject(r)) throw new TypeError('The iterator result is not an Object');
          result = r.done ? { done: true } : Promise.resolve(r.value).then((v) => ({ done: false, value: v }));
        }
      } catch (e) {
        done = true;
        result = Promise.reject(e);
      }
      Promise.resolve(result).then((r) => {
        let v;
        try {
          if (!isObject(r)) throw new TypeError('The iterator result is not an Object');
          if (r.done) { done = true; subscriber.complete(); return; }
          v = r.value;
        } catch (e) {
          fail(e);
          return;
        }
        subscriber.next(v);
        step();
      }, fail);
    };
    step();
  };

  // ------------------------------------------------------------ interfaces
  const expose = (name, C) => {
    for (const o of [C, C.prototype]) {
      for (const [k, d] of Object.entries(Object.getOwnPropertyDescriptors(o))) {
        if (k !== 'constructor' && d.configurable && (o !== C || k === 'from')) Object.defineProperty(o, k, Object.assign(d, { enumerable: true }));
      }
    }
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };
  expose('Subscriber', Subscriber);
  expose('Observable', Observable);

  const { addEventListener } = EventTarget.prototype;
  const { when } = {
    when(type, options = {}) {
      const target = this === undefined || this === null ? G : this;
      if (!(target instanceof EventTarget)) throw new TypeError('Illegal invocation');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'when' on 'EventTarget': 1 argument required, but only 0 present.");
      type = String(type);
      if (options !== null && !isObject(options)) throw new TypeError("Failed to execute 'when' on 'EventTarget': The provided value is not of type 'ObservableEventListenerOptions'.");
      const listener = { capture: Boolean(options && options.capture) };
      const passive = options ? options.passive : undefined;
      if (passive !== undefined) listener.passive = Boolean(passive);
      return make((subscriber) => {
        const { signal } = subscriber;
        if (signal.aborted) return;
        Reflect.apply(addEventListener, target, [type, (e) => subscriber.next(e), Object.assign({ signal }, listener)]);
      });
    },
  };
  Object.defineProperty(EventTarget.prototype, 'when', { value: when, writable: true, enumerable: true, configurable: true });
})
