// Prioritized task scheduling (https://wicg.github.io/scheduling-apis/):
// `scheduler.postTask()`, `scheduler.yield()`, TaskController, TaskSignal
// and TaskPriorityChangeEvent, in windows and workers (see scheduler.rs).
// Tasks are event-loop tasks with a priority (`N.post`): the loop runs the
// due task of the highest priority first.
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });

  // https://wicg.github.io/scheduling-apis/#enumdef-taskpriority
  const PRIORITIES = ['user-blocking', 'user-visible', 'background'];
  const toPriority = (v, what) => {
    const s = String(v);
    if (!PRIORITIES.includes(s)) {
      throw new TypeError(`Failed to ${what}: The provided value '${s}' is not a valid enum value of type TaskPriority.`);
    }
    return s;
  };
  // The event loop's priority of a task (scheduler.rs): continuations
  // (`yield()`) just above the tasks of the same priority; `user-visible`
  // tasks are ordered with the page's other tasks.
  const level = (priority, continuation) => PRIORITIES.indexOf(priority) * 2 + (continuation ? 0 : 1);

  // ------------------------------------------------------------ TaskPriorityChangeEvent
  const previous = new WeakMap();
  class TaskPriorityChangeEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) {
        throw new TypeError(`Failed to construct 'TaskPriorityChangeEvent': 2 arguments required, but only ${arguments.length} present.`);
      }
      if (init === null || init === undefined || typeof init !== 'object' && typeof init !== 'function') {
        throw new TypeError("Failed to construct 'TaskPriorityChangeEvent': The provided value is not of type 'TaskPriorityChangeEventInit'.");
      }
      const prev = init.previousPriority;
      if (prev === undefined) {
        throw new TypeError("Failed to construct 'TaskPriorityChangeEvent': Failed to read the 'previousPriority' property from 'TaskPriorityChangeEventInit': Required member is undefined.");
      }
      super(type, init);
      previous.set(this, toPriority(prev, "construct 'TaskPriorityChangeEvent'"));
    }
    get previousPriority() {
      if (!previous.has(this)) throw new TypeError('Illegal invocation');
      return previous.get(this);
    }
  }
  tag(TaskPriorityChangeEvent, 'TaskPriorityChangeEvent');

  // ------------------------------------------------------------ TaskSignal
  // https://wicg.github.io/scheduling-apis/#sec-task-signal
  // A TaskSignal is an AbortSignal (made by the native AbortController or
  // AbortSignal.any) with TaskSignal's prototype and this state.
  const signals = new WeakMap();
  const stateOf = (s) => {
    const st = signals.get(s);
    if (!st) throw new TypeError('Illegal invocation');
    return st;
  };
  const makeTaskSignal = (s, priority) => {
    Object.setPrototypeOf(s, TaskSignal.prototype);
    // `dependent`/`source`: priority propagation (TaskSignal.any);
    // `tasks`: the queued tasks that follow this signal's priority.
    signals.set(s, { priority, changing: false, dependent: false, source: null, dependents: [], tasks: new Set() });
    return s;
  };
  // https://wicg.github.io/scheduling-apis/#tasksignal-signal-priority-change
  const priorityChange = (signal, priority) => {
    const st = signals.get(signal);
    if (st.changing) throw new DOMException("Failed to execute 'setPriority' on 'TaskController': Cannot change the priority of a signal while its prioritychange event is being dispatched.", 'NotAllowedError');
    if (st.priority === priority) return;
    st.changing = true;
    const previousPriority = st.priority;
    st.priority = priority;
    for (const task of st.tasks) task.reprioritize();
    try {
      signal.dispatchEvent(new TaskPriorityChangeEvent('prioritychange', { previousPriority }));
      for (const d of st.dependents.slice()) priorityChange(d, priority);
    } finally {
      st.changing = false;
    }
  };

  class TaskSignal extends AbortSignal {
    constructor() { illegal(); }
    get priority() { return stateOf(this).priority; }
    // https://wicg.github.io/scheduling-apis/#dom-tasksignal-any
    static any(list, init) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'any' on 'TaskSignal': 1 argument required, but only 0 present.");
      if (init !== undefined && init !== null && typeof init !== 'object' && typeof init !== 'function') {
        throw new TypeError("Failed to execute 'any' on 'TaskSignal': The provided value is not of type 'TaskSignalAnyInit'.");
      }
      let source = init == null || init.priority === undefined ? 'user-visible' : init.priority;
      if (!(source instanceof TaskSignal && signals.has(source))) source = toPriority(source, "execute 'any' on 'TaskSignal'");
      const s = AbortSignal.any(list);
      if (typeof source === 'string') {
        makeTaskSignal(s, source);
        return s;
      }
      // A dependent signal follows the priority of the source's source.
      let src = source;
      const srcState = signals.get(src);
      if (srcState.dependent && srcState.source) src = srcState.source;
      makeTaskSignal(s, signals.get(src).priority);
      const st = signals.get(s);
      st.dependent = true;
      st.source = src;
      signals.get(src).dependents.push(s);
      return s;
    }
  }
  {
    const P = TaskSignal.prototype;
    const handlers = new WeakMap();
    getter(P, 'onprioritychange', function () {
      stateOf(this);
      return handlers.get(this) || null;
    }, function (v) {
      stateOf(this);
      const old = handlers.get(this);
      if (old) this.removeEventListener('prioritychange', old);
      if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
        handlers.set(this, v);
        this.addEventListener('prioritychange', v);
      } else {
        handlers.delete(this);
      }
    });
  }
  tag(TaskSignal, 'TaskSignal');

  // ------------------------------------------------------------ TaskController
  // https://wicg.github.io/scheduling-apis/#sec-task-controller
  class TaskController extends AbortController {
    constructor(init) {
      if (init !== undefined && init !== null && typeof init !== 'object' && typeof init !== 'function') {
        throw new TypeError("Failed to construct 'TaskController': The provided value is not of type 'TaskControllerInit'.");
      }
      const p = init == null || init.priority === undefined ? 'user-visible' : toPriority(init.priority, "construct 'TaskController'");
      super();
      makeTaskSignal(this.signal, p);
    }
    setPriority(priority) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'setPriority' on 'TaskController': 1 argument required, but only 0 present.");
      const p = toPriority(priority, "execute 'setPriority' on 'TaskController'");
      priorityChange(this.signal, p);
    }
  }
  tag(TaskController, 'TaskController');

  // ------------------------------------------------------------ Scheduler
  // https://wicg.github.io/scheduling-apis/#sec-scheduler
  // The scheduling state of a running task (its abort and priority
  // sources) is the script's continuation data (`N.context()`): promise
  // reactions and microtasks created while it is set keep it, so that
  // `yield()` inherits it across `await`s.
  class SchedulingState {
    constructor(signal, source) { this.signal = signal; this.source = source; }
  }
  const inherited = () => {
    const s = N.context();
    return s instanceof SchedulingState ? s : null;
  };
  // Runs `f` with the scheduling state `state`.
  const withState = (state, f) => {
    const saved = N.context();
    N.setContext(state);
    try {
      return f();
    } finally {
      N.setContext(saved);
    }
  };

  // `queued` until it runs, `running` while its callback runs, then `done`.
  class SchedulerTask {
    constructor(callback, resolve, reject, signal, prioritySource, continuation) {
      this.callback = callback; this.resolve = resolve; this.reject = reject;
      this.signal = signal; this.source = prioritySource; this.continuation = continuation;
      this.id = 0;
      this.state = 'queued';
      this.onabort = null;
    }
    priority() {
      return typeof this.source === 'string' ? this.source : signals.get(this.source).priority;
    }
    queue(delay) {
      if (typeof this.source !== 'string') signals.get(this.source).tasks.add(this);
      this.id = N.post(() => this.run(), level(this.priority(), this.continuation), delay);
    }
    reprioritize() {
      if (this.state === 'queued') N.setPriority(this.id, level(this.priority(), this.continuation));
    }
    finish() {
      this.state = 'done';
      if (typeof this.source !== 'string') signals.get(this.source).tasks.delete(this);
      if (this.onabort) this.signal.removeEventListener('abort', this.onabort);
      this.onabort = null;
    }
    // The signal's abort algorithm: a queued task is removed; a running
    // one's promise is rejected (resolving it afterwards does nothing).
    abort() {
      if (this.state === 'done') return;
      if (this.state === 'queued') {
        N.cancel(this.id);
        this.finish();
      }
      this.reject(this.signal.reason);
    }
    run() {
      if (this.state !== 'queued') return;
      this.state = 'running';
      if (typeof this.source !== 'string') signals.get(this.source).tasks.delete(this);
      withState(new SchedulingState(this.signal, this.source), () => {
        try {
          this.resolve(this.callback());
        } catch (e) {
          this.reject(e);
        }
      });
      this.finish();
    }
  }

  const schedule = (callback, signal, source, continuation, delay) =>
    new Promise((resolve, reject) => {
      const task = new SchedulerTask(callback, resolve, reject, signal, source, continuation);
      if (signal) {
        task.onabort = () => task.abort();
        signal.addEventListener('abort', task.onabort);
      }
      task.queue(delay);
    });

  // A window whose document is not fully active (a removed frame's)
  // schedules nothing.
  const inactive = () => G.document !== undefined && !N.navState()[0];
  const notActive = () => Promise.reject(new DOMException('Current window is detached.', 'NotSupportedError'));

  const isSignal = (v) => {
    try {
      Reflect.apply(Object.getOwnPropertyDescriptor(AbortSignal.prototype, 'aborted').get, v, []);
      return true;
    } catch (e) {
      return false;
    }
  };

  class Scheduler {
    constructor(token) { if (token !== TOKEN) illegal(); }
    // https://wicg.github.io/scheduling-apis/#dom-scheduler-posttask
    postTask(callback, options) {
      if (!(this instanceof Scheduler)) throw new TypeError('Illegal invocation');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'postTask' on 'Scheduler': 1 argument required, but only 0 present.");
      if (typeof callback !== 'function') throw new TypeError("Failed to execute 'postTask' on 'Scheduler': The callback provided as parameter 1 is not a function.");
      if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
        throw new TypeError("Failed to execute 'postTask' on 'Scheduler': The provided value is not of type 'SchedulerPostTaskOptions'.");
      }
      const o = options == null ? {} : options;
      // Dictionary members in lexicographic order: delay, priority, signal.
      let delay = o.delay === undefined ? 0 : Number(o.delay);
      if (!Number.isFinite(delay)) delay = 0;
      delay = Math.trunc(delay);
      if (delay < 0) delay = Number.MAX_SAFE_INTEGER;
      const priority = o.priority === undefined ? undefined : toPriority(o.priority, "execute 'postTask' on 'Scheduler'");
      const signal = o.signal === undefined ? undefined : o.signal;
      if (signal !== undefined && !isSignal(signal)) {
        throw new TypeError("Failed to execute 'postTask' on 'Scheduler': Failed to read the 'signal' property from 'SchedulerPostTaskOptions': Failed to convert value to 'AbortSignal'.");
      }
      if (inactive()) return notActive();
      if (signal && signal.aborted) return Promise.reject(signal.reason);
      let source = 'user-visible';
      if (priority !== undefined) source = priority;
      else if (signal && signals.has(signal)) source = signal;
      return schedule(callback, signal, source, false, delay);
    }
    // https://wicg.github.io/scheduling-apis/#dom-scheduler-yield
    yield() {
      if (!(this instanceof Scheduler)) return Promise.reject(new TypeError('Illegal invocation'));
      const state = inherited();
      const signal = state ? state.signal : undefined;
      const source = state ? state.source : 'user-visible';
      if (inactive()) return notActive();
      if (signal && signal.aborted) return Promise.reject(signal.reason);
      return schedule(() => undefined, signal, source, true, 0);
    }
  }
  tag(Scheduler, 'Scheduler');

  // requestIdleCallback (window only): idle callbacks are the lowest
  // priority tasks (after `background` ones), with a `background`
  // scheduling state (https://w3c.github.io/requestidlecallback/).
  if (typeof G.requestIdleCallback === 'function') {
    const IDLE = 6;
    let idleId = 0;
    const idle = new Map();
    const deadline = (start, didTimeout) => {
      const d = { didTimeout, timeRemaining: () => (didTimeout ? 0 : Math.max(0, 50 - (performance.now() - start))) };
      return d;
    };
    const run = (id, didTimeout) => {
      const entry = idle.get(id);
      if (!entry) return;
      idle.delete(id);
      N.cancel(entry.task);
      if (entry.timer) N.cancel(entry.timer);
      withState(new SchedulingState(undefined, 'background'), () => {
        try {
          entry.cb.call(undefined, deadline(performance.now(), didTimeout));
        } catch (e) {
          reportError(e);
        }
      });
    };
    global('requestIdleCallback', function requestIdleCallback(cb, options) {
      if (typeof cb !== 'function') throw new TypeError("Failed to execute 'requestIdleCallback' on 'Window': The callback provided as parameter 1 is not a function.");
      const id = ++idleId;
      const entry = { cb, task: 0, timer: 0 };
      idle.set(id, entry);
      entry.task = N.post(() => run(id, false), IDLE, 0);
      const timeout = options == null ? 0 : Number(options.timeout) || 0;
      if (timeout > 0) entry.timer = N.post(() => run(id, true), 3, timeout);
      return id;
    });
    global('cancelIdleCallback', function cancelIdleCallback(id) {
      const entry = idle.get(Number(id));
      if (!entry) return;
      idle.delete(Number(id));
      N.cancel(entry.task);
      if (entry.timer) N.cancel(entry.timer);
    });
  }

  // Interface objects: prototype members are enumerable, as for WebIDL.
  for (const C of [TaskPriorityChangeEvent, TaskSignal, TaskController, Scheduler]) {
    for (const k of Object.getOwnPropertyNames(C.prototype)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, k);
      d.enumerable = true;
      Object.defineProperty(C.prototype, k, d);
    }
  }
  {
    const d = Object.getOwnPropertyDescriptor(TaskSignal, 'any');
    d.enumerable = true;
    Object.defineProperty(TaskSignal, 'any', d);
  }
  global('TaskPriorityChangeEvent', TaskPriorityChangeEvent);
  global('TaskSignal', TaskSignal);
  global('TaskController', TaskController);
  global('Scheduler', Scheduler);
  const theScheduler = new Scheduler(TOKEN);
  // [Replaceable] readonly attribute Scheduler scheduler;
  def(G, 'scheduler', {
    enumerable: true,
    get() { return theScheduler; },
    set(v) {
      Object.defineProperty(G, 'scheduler', { value: v, writable: true, configurable: true, enumerable: true });
    },
  });
})
