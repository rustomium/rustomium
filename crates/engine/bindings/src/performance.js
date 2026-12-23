// The performance timeline (https://w3c.github.io/performance-timeline/)
// and its entry types, in windows and workers (see timeline.rs): User
// Timing marks and measures, Navigation Timing (Level 2 entry and the
// Level 1 `performance.timing`/`navigation`), Resource Timing, Paint
// Timing, Largest Contentful Paint, Layout Instability, Long Tasks and
// Event Timing, with PerformanceObserver.
//
// Entries measured by the engine (paint, LCP, layout shifts, long tasks,
// events, resources) come from timeline.rs through the `timeline` hook;
// the paint, LCP and layout-shift ones are measured on the frames the
// renderer paints.
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Performance || !G.performance) return;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const PP = Performance.prototype;
  const perf = G.performance;
  const now = () => perf.now();
  const WINDOW = N.isWindow();
  const isWindow = () => WINDOW;

  // Entries keep their attributes here (not as own properties).
  const E = new WeakMap();
  const slot = (o, iface) => {
    const s = E.get(o);
    if (!s || (iface && !s[iface])) throw new TypeError('Illegal invocation');
    return s;
  };
  // The interfaces' prototype members are enumerable accessors / methods.
  const rect = (r) => (r ? new DOMRectReadOnly(r[0], r[1], r[2], r[3]) : new DOMRectReadOnly());
  const attributes = (C, iface, names) => {
    for (const k of names) getter(C.prototype, k, function () { return slot(this, iface)[k]; });
  };
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const json = (o, names) => {
    const r = {};
    for (const k of names) r[k] = o[k];
    return r;
  };
  // The times of entries are coarsened as those of performance.now(): what
  // happened before a call of it is not later than what it returns.
  const coarse = (t) => Math.floor(t * 10 + 1e-6) * 0.1;

  // ------------------------------------------------------------ PerformanceEntry
  class PerformanceEntry {
    constructor(token) { if (token !== TOKEN) illegal(); }
    toJSON() { return json(this, ['name', 'entryType', 'startTime', 'duration']); }
  }
  attributes(PerformanceEntry, 'entry', ['name', 'entryType', 'startTime', 'duration']);
  tag(PerformanceEntry, 'PerformanceEntry');
  const make = (C, fields) => {
    const o = Reflect.construct(PerformanceEntry, [TOKEN], C);
    E.set(o, Object.assign({ entry: true }, fields));
    return o;
  };

  // ------------------------------------------------------------ User Timing
  // https://w3c.github.io/user-timing/
  const NAV_ATTRS = ['unloadEventStart', 'unloadEventEnd', 'redirectStart', 'redirectEnd', 'fetchStart',
    'domainLookupStart', 'domainLookupEnd', 'connectStart', 'connectEnd', 'secureConnectionStart', 'requestStart',
    'responseStart', 'responseEnd', 'domLoading', 'domInteractive', 'domContentLoadedEventStart',
    'domContentLoadedEventEnd', 'domComplete', 'loadEventStart', 'loadEventEnd'];
  const cloneDetail = (d) => (d === undefined || d === null ? null : G.structuredClone ? G.structuredClone(d) : d);
  class PerformanceMark extends PerformanceEntry {
    constructor(markName, markOptions) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'PerformanceMark': 1 argument required, but only 0 present.");
      const name = String(markName);
      if (isWindow() && NAV_ATTRS.includes(name)) {
        throw new DOMException(`Failed to construct 'PerformanceMark': '${name}' is part of the PerformanceTiming interface, and cannot be used as a mark name.`, 'SyntaxError');
      }
      if (markOptions !== undefined && markOptions !== null && typeof markOptions !== 'object' && typeof markOptions !== 'function') {
        throw new TypeError("Failed to construct 'PerformanceMark': The provided value is not of type 'PerformanceMarkOptions'.");
      }
      const o = markOptions == null ? {} : markOptions;
      const detail = o.detail;
      let startTime;
      if (o.startTime !== undefined) {
        startTime = Number(o.startTime);
        if (!Number.isFinite(startTime)) throw new TypeError("Failed to construct 'PerformanceMark': The provided double value is non-finite.");
        if (startTime < 0) throw new TypeError("Failed to construct 'PerformanceMark': 'startTime' cannot be negative.");
      } else {
        startTime = now();
      }
      super(TOKEN);
      E.set(this, { entry: true, mark: true, name, entryType: 'mark', startTime, duration: 0, detail: cloneDetail(detail) });
    }
  }
  attributes(PerformanceMark, 'mark', ['detail']);
  tag(PerformanceMark, 'PerformanceMark');
  class PerformanceMeasure extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
  }
  attributes(PerformanceMeasure, 'measure', ['detail']);
  tag(PerformanceMeasure, 'PerformanceMeasure');

  // ------------------------------------------------------------ Resource and Navigation Timing
  // https://w3c.github.io/resource-timing/, https://w3c.github.io/navigation-timing/
  const RESOURCE_ATTRS = ['initiatorType', 'deliveryType', 'nextHopProtocol', 'workerStart', 'redirectStart',
    'redirectEnd', 'fetchStart', 'domainLookupStart', 'domainLookupEnd', 'connectStart', 'connectEnd',
    'secureConnectionStart', 'requestStart', 'firstInterimResponseStart', 'finalResponseHeadersStart', 'responseStart',
    'responseEnd', 'transferSize', 'encodedBodySize', 'decodedBodySize', 'responseStatus', 'renderBlockingStatus',
    'contentType', 'contentEncoding'];
  class PerformanceServerTiming {
    constructor(token) { if (token !== TOKEN) illegal(); }
    toJSON() { return json(this, ['name', 'duration', 'description']); }
  }
  attributes(PerformanceServerTiming, 'server', ['name', 'duration', 'description']);
  tag(PerformanceServerTiming, 'PerformanceServerTiming');
  class PerformanceResourceTiming extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    get serverTiming() { return slot(this, 'resource').serverTiming.slice(); }
    toJSON() {
      const o = super.toJSON();
      for (const k of RESOURCE_ATTRS) o[k] = this[k];
      o.serverTiming = this.serverTiming.map((s) => s.toJSON());
      return o;
    }
  }
  attributes(PerformanceResourceTiming, 'resource', RESOURCE_ATTRS);
  tag(PerformanceResourceTiming, 'PerformanceResourceTiming');

  // Navigation stamps (relative to the time origin).
  const stamps = { domInteractive: 0, domContentLoadedEventStart: 0, domContentLoadedEventEnd: 0, domComplete: 0, loadEventStart: 0, loadEventEnd: 0 };
  const NAVIGATION_ATTRS = ['unloadEventStart', 'unloadEventEnd', 'domInteractive', 'domContentLoadedEventStart',
    'domContentLoadedEventEnd', 'domComplete', 'loadEventStart', 'loadEventEnd', 'type', 'redirectCount',
    'activationStart', 'criticalCHRestart'];
  class PerformanceNavigationTiming extends PerformanceResourceTiming {
    constructor() { super(); illegal(); }
    get notRestoredReasons() { slot(this, 'navigation'); return null; }
    toJSON() {
      const o = super.toJSON();
      for (const k of NAVIGATION_ATTRS) o[k] = this[k];
      return o;
    }
  }
  for (const k of NAVIGATION_ATTRS) {
    getter(PerformanceNavigationTiming.prototype, k, function () {
      const s = slot(this, 'navigation');
      return k in stamps ? stamps[k] : s[k];
    });
  }
  getter(PerformanceNavigationTiming.prototype, 'duration', function () {
    slot(this, 'navigation');
    return stamps.loadEventEnd;
  });
  tag(PerformanceNavigationTiming, 'PerformanceNavigationTiming');

  // ------------------------------------------------------------ Paint Timing, LCP, Layout Instability
  class PerformancePaintTiming extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
  }
  tag(PerformancePaintTiming, 'PerformancePaintTiming');

  // An element of an entry, while it is connected to a fully active
  // document (LCP's and Event Timing's "get an element"). The engine
  // gives elements as node references (numbers), resolved only when
  // asked: an entry does not keep its element alive (nor make a wrapper
  // for it), and a node that was freed since is not connected.
  const exposed = (el) => (typeof el === 'number' ? N.node(el, true) : el && el.isConnected ? el : null);
  class LargestContentfulPaint extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    get element() { return exposed(slot(this, 'lcp').element); }
    toJSON() { return json(this, ['name', 'entryType', 'startTime', 'duration', 'size', 'renderTime', 'loadTime', 'id', 'url']); }
  }
  attributes(LargestContentfulPaint, 'lcp', ['renderTime', 'loadTime', 'size', 'id', 'url']);
  tag(LargestContentfulPaint, 'LargestContentfulPaint');

  class LayoutShiftAttribution {
    constructor(token) { if (token !== TOKEN) illegal(); }
    get node() { return exposed(slot(this, 'attribution').node); }
    toJSON() { return { previousRect: this.previousRect, currentRect: this.currentRect }; }
  }
  attributes(LayoutShiftAttribution, 'attribution', ['previousRect', 'currentRect']);
  tag(LayoutShiftAttribution, 'LayoutShiftAttribution');
  class LayoutShift extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    toJSON() {
      const o = json(this, ['name', 'entryType', 'startTime', 'duration', 'value', 'hadRecentInput', 'lastInputTime']);
      o.sources = this.sources.map((s) => s.toJSON());
      return o;
    }
  }
  attributes(LayoutShift, 'shift', ['value', 'hadRecentInput', 'lastInputTime']);
  // The attributions are made when first asked for (most entries are
  // only buffered, or only their value is read).
  getter(LayoutShift.prototype, 'sources', function () {
    const st = slot(this, 'shift');
    if (!st.sources) {
      st.sources = Object.freeze(st.rawSources.map((s) => {
        const a = new LayoutShiftAttribution(TOKEN);
        E.set(a, { attribution: true, node: s[0], previousRect: rect(s[1]), currentRect: rect(s[2]) });
        return a;
      }));
      st.rawSources = null;
    }
    return st.sources;
  });
  tag(LayoutShift, 'LayoutShift');

  // ------------------------------------------------------------ Long Tasks
  // https://w3c.github.io/longtasks/
  class TaskAttributionTiming extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    toJSON() { return json(this, ['name', 'entryType', 'startTime', 'duration', 'containerType', 'containerSrc', 'containerId', 'containerName']); }
  }
  attributes(TaskAttributionTiming, 'taskattribution', ['containerType', 'containerSrc', 'containerId', 'containerName']);
  tag(TaskAttributionTiming, 'TaskAttributionTiming');
  class PerformanceLongTaskTiming extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    toJSON() {
      const o = super.toJSON();
      o.attribution = this.attribution.map((a) => a.toJSON());
      return o;
    }
  }
  attributes(PerformanceLongTaskTiming, 'longtask', ['attribution']);
  tag(PerformanceLongTaskTiming, 'PerformanceLongTaskTiming');

  // ------------------------------------------------------------ Event Timing
  // https://w3c.github.io/event-timing/
  class PerformanceEventTiming extends PerformanceEntry {
    constructor() { super(TOKEN); illegal(); }
    get target() { return exposed(slot(this, 'event').target); }
    toJSON() {
      return json(this, ['name', 'entryType', 'startTime', 'duration', 'processingStart', 'processingEnd', 'cancelable', 'interactionId']);
    }
  }
  attributes(PerformanceEventTiming, 'event', ['processingStart', 'processingEnd', 'cancelable', 'interactionId']);
  tag(PerformanceEventTiming, 'PerformanceEventTiming');
  // The event types Event Timing measures.
  const EVENT_TYPES = ['auxclick', 'beforeinput', 'click', 'compositionend', 'compositionstart', 'compositionupdate',
    'contextmenu', 'dblclick', 'dragend', 'dragenter', 'dragleave', 'dragover', 'dragstart', 'drop', 'gotpointercapture',
    'input', 'keydown', 'keypress', 'keyup', 'lostpointercapture', 'mousedown', 'mouseenter', 'mouseleave', 'mouseout',
    'mouseover', 'mouseup', 'pointercancel', 'pointerdown', 'pointerenter', 'pointerleave', 'pointerout', 'pointerover',
    'pointerup', 'touchcancel', 'touchend', 'touchstart'];
  const counts = new Map(EVENT_TYPES.map((t) => [t, 0]));
  class EventCounts {
    constructor(token) { if (token !== TOKEN) illegal(); }
    get size() { return counts.size; }
    get(k) { return counts.get(String(k)); }
    has(k) { return counts.has(String(k)); }
    entries() { return counts.entries(); }
    keys() { return counts.keys(); }
    values() { return counts.values(); }
    forEach(cb, thisArg) {
      if (typeof cb !== 'function') throw new TypeError("Failed to execute 'forEach' on 'EventCounts': The callback provided as parameter 1 is not a function.");
      for (const [k, v] of counts) cb.call(thisArg, v, k, this);
    }
  }
  Object.defineProperty(EventCounts.prototype, Symbol.iterator, { value: EventCounts.prototype.entries, writable: true, configurable: true });
  tag(EventCounts, 'EventCounts');
  const eventCounts = new EventCounts(TOKEN);
  let interactionCount = 0;

  // ------------------------------------------------------------ the timeline
  // Per entry type: whether it is supported in windows only, its buffer
  // size, and whether getEntries() returns it
  // (https://w3c.github.io/timing-entrytypes-registry/).
  const TYPES = {
    'element': { window: true, max: 150, timeline: false },
    'event': { window: true, max: 150, timeline: false },
    'first-input': { window: true, max: 1, timeline: true },
    'largest-contentful-paint': { window: true, max: 150, timeline: false },
    'layout-shift': { window: true, max: 150, timeline: false },
    'longtask': { window: true, max: 200, timeline: false },
    'mark': { window: false, max: Infinity, timeline: true },
    'measure': { window: false, max: Infinity, timeline: true },
    'navigation': { window: true, max: Infinity, timeline: true },
    'paint': { window: true, max: 2, timeline: true },
    'resource': { window: false, max: Infinity, timeline: true },
  };
  // (Element Timing is not implemented.)
  const IMPLEMENTED = Object.keys(TYPES).filter((t) => t !== 'element');
  let supported = null;
  const supportedTypes = () => {
    if (!supported) supported = Object.freeze(IMPLEMENTED.filter((t) => isWindow() || !TYPES[t].window).sort());
    return supported;
  };
  const isSupported = (t) => supportedTypes().includes(t);

  const buffers = new Map(Object.keys(TYPES).map((t) => [t, []]));
  const dropped = new Map(Object.keys(TYPES).map((t) => [t, 0]));
  // The resource timing buffer (https://w3c.github.io/resource-timing/#sec-extensions-performance-interface).
  let resourceLimit = 250;
  const secondary = [];
  let bufferFullPending = false;

  const observers = [];
  let observerTaskQueued = false;

  const byStartTime = (list) => list.slice().sort((a, b) => a.startTime - b.startTime);
  const filtered = (list, name, type) => list.filter((e) => (name === undefined || e.name === name) && (type === undefined || e.entryType === type));

  // https://w3c.github.io/performance-timeline/#queue-a-performanceobserver-task
  const queueObserverTask = () => {
    if (observerTaskQueued) return;
    observerTaskQueued = true;
    N.queueTask(() => {
      observerTaskQueued = false;
      for (const po of observers.slice()) {
        const st = O.get(po);
        if (!st.buffer.length) continue;
        const entries = st.buffer;
        st.buffer = [];
        const list = new PerformanceObserverEntryList(TOKEN, entries);
        let droppedEntriesCount;
        if (st.requiresDropped) {
          droppedEntriesCount = 0;
          for (const o of st.options) droppedEntriesCount += dropped.get(o.type) || 0;
          st.requiresDropped = false;
        }
        try {
          st.callback.call(po, list, po, droppedEntriesCount === undefined ? {} : { droppedEntriesCount });
        } catch (e) {
          if (typeof G.reportError === "function") G.reportError(e);
        }
      }
    });
  };
  const observes = (st, entry) => st.options.some((o) => o.type === entry.entryType
    && (entry.entryType !== 'event' || entry.duration >= o.durationThreshold));
  // https://w3c.github.io/performance-timeline/#queue-a-performanceentry
  const queueEntry = (entry, addToBuffer = true) => {
    let interested = false;
    for (const po of observers) {
      const st = O.get(po);
      if (observes(st, entry)) {
        st.buffer.push(entry);
        interested = true;
      }
    }
    if (interested) queueObserverTask();
    if (!addToBuffer) return;
    const type = entry.entryType;
    // Event entries are buffered from 104 ms (Event Timing's "should add
    // PerformanceEventTiming" without options).
    if (type === 'event' && !(entry.duration >= 104)) return;
    const buf = buffers.get(type);
    if (buf.length >= TYPES[type].max) dropped.set(type, dropped.get(type) + 1);
    else buf.push(entry);
  };

  // Whether an entry of `type` would be buffered or observed (one that is
  // not is only counted as dropped, see `queueEntry`).
  const wanted = (type) => buffers.get(type).length < TYPES[type].max
    || observers.some((po) => O.get(po).options.some((o) => o.type === type));

  // https://w3c.github.io/resource-timing/#sec-extensions-performance-interface
  const bufferResource = (entry) => {
    const buf = buffers.get('resource');
    if (!bufferFullPending && secondary.length === 0 && buf.length < resourceLimit) {
      buf.push(entry);
      return;
    }
    secondary.push(entry);
    if (bufferFullPending) return;
    bufferFullPending = true;
    N.queueTask(() => {
      // "Fire a buffer full event" until the secondary buffer is empty.
      while (secondary.length) {
        const before = buffers.get('resource').length;
        if (before >= resourceLimit) {
          perf.dispatchEvent(new Event('resourcetimingbufferfull', { bubbles: true }));
        }
        const room = resourceLimit - buffers.get('resource').length;
        if (room <= 0) {
          // Still full: the entries that wait are dropped.
          dropped.set('resource', dropped.get('resource') + secondary.length);
          secondary.length = 0;
          break;
        }
        buffers.get('resource').push(...secondary.splice(0, room));
      }
      bufferFullPending = false;
    });
  };
  const queueResource = (entry) => {
    queueEntry(entry, false);
    bufferResource(entry);
  };

  // ------------------------------------------------------------ PerformanceObserver
  // https://w3c.github.io/performance-timeline/#the-performanceobserver-interface
  const O = new WeakMap();
  class PerformanceObserverEntryList {
    constructor(token, entries) {
      if (token !== TOKEN) illegal();
      E.set(this, { list: byStartTime(entries) });
    }
    getEntries() { return slot(this, 'list').list.slice(); }
    getEntriesByType(type) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getEntriesByType' on 'PerformanceObserverEntryList': 1 argument required, but only 0 present.");
      return filtered(slot(this, 'list').list, undefined, String(type));
    }
    getEntriesByName(name, type) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getEntriesByName' on 'PerformanceObserverEntryList': 1 argument required, but only 0 present.");
      return filtered(slot(this, 'list').list, String(name), type === undefined ? undefined : String(type));
    }
  }
  tag(PerformanceObserverEntryList, 'PerformanceObserverEntryList');

  class PerformanceObserver {
    constructor(callback) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'PerformanceObserver': 1 argument required, but only 0 present.");
      if (typeof callback !== 'function') throw new TypeError("Failed to construct 'PerformanceObserver': The callback provided as parameter 1 is not a function.");
      O.set(this, { callback, buffer: [], options: [], kind: null, requiresDropped: false });
    }
    static get supportedEntryTypes() { return supportedTypes(); }
    observe(options) {
      const st = O.get(this);
      if (!st) throw new TypeError('Illegal invocation');
      if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': The provided value is not of type 'PerformanceObserverInit'.");
      }
      const o = options == null ? {} : options;
      // Dictionary members in lexicographic order.
      const buffered = o.buffered === undefined ? undefined : !!o.buffered;
      const threshold = o.durationThreshold === undefined ? undefined : Number(o.durationThreshold);
      let entryTypes;
      if (o.entryTypes !== undefined) {
        if (o.entryTypes === null || typeof o.entryTypes !== 'object' || typeof o.entryTypes[Symbol.iterator] !== 'function') {
          throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': The provided value cannot be converted to a sequence.");
        }
        entryTypes = Array.from(o.entryTypes, String);
      }
      const type = o.type === undefined ? undefined : String(o.type);
      if (entryTypes === undefined && type === undefined) {
        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': A Performance Observer MUST have either type or entryTypes.");
      }
      if (entryTypes !== undefined && type !== undefined) {
        throw new TypeError("Failed to execute 'observe' on 'PerformanceObserver': An observe() call MUST NOT include both entryTypes and type arguments.");
      }
      const kind = entryTypes !== undefined ? 'multiple' : 'single';
      if (st.kind === null) st.kind = kind;
      else if (st.kind !== kind) {
        throw new DOMException(`Failed to execute 'observe' on 'PerformanceObserver': This observer has performed observe({${st.kind === 'multiple' ? 'entryTypes' : 'type'}:...}, therefore it cannot perform observe({${kind === 'multiple' ? 'entryTypes' : 'type'}:...}).`, 'InvalidModificationError');
      }
      st.requiresDropped = true;
      const register = () => {
        if (!observers.includes(this)) observers.push(this);
      };
      if (kind === 'multiple') {
        const types = entryTypes.filter(isSupported);
        if (!types.length) {
          console.warn('The entry types are not supported: no entry types to observe.');
          return;
        }
        st.options = [...new Set(types)].map((t) => ({ type: t, durationThreshold: 104 }));
        register();
        return;
      }
      if (!isSupported(type)) {
        console.warn(`The entry type '${type}' does not exist or isn't supported.`);
        return;
      }
      const durationThreshold = threshold === undefined || Number.isNaN(threshold) ? 104 : Math.max(16, threshold);
      const existing = st.options.find((x) => x.type === type);
      if (existing) existing.durationThreshold = durationThreshold;
      else st.options.push({ type, durationThreshold });
      register();
      if (buffered) {
        const opt = st.options.find((x) => x.type === type);
        const entries = buffers.get(type).filter((e) => observes({ options: [opt] }, e));
        if (entries.length) {
          st.buffer.push(...entries);
          queueObserverTask();
        }
      }
    }
    disconnect() {
      const st = O.get(this);
      if (!st) throw new TypeError('Illegal invocation');
      const i = observers.indexOf(this);
      if (i >= 0) observers.splice(i, 1);
      st.buffer = [];
      st.options = [];
    }
    takeRecords() {
      const st = O.get(this);
      if (!st) throw new TypeError('Illegal invocation');
      const r = st.buffer;
      st.buffer = [];
      return r;
    }
  }
  tag(PerformanceObserver, 'PerformanceObserver');

  // ------------------------------------------------------------ Performance members
  const timeline = () => {
    let all = [];
    for (const [t, buf] of buffers) if (TYPES[t].timeline) all = all.concat(buf);
    return byStartTime(all);
  };
  method(PP, 'getEntries', function getEntries() { return timeline(); });
  method(PP, 'getEntriesByType', function getEntriesByType(type) {
    if (arguments.length < 1) throw new TypeError("Failed to execute 'getEntriesByType' on 'Performance': 1 argument required, but only 0 present.");
    const t = String(type);
    return TYPES[t] && TYPES[t].timeline && isSupported(t) ? byStartTime(buffers.get(t)) : [];
  });
  method(PP, 'getEntriesByName', function getEntriesByName(name, type) {
    if (arguments.length < 1) throw new TypeError("Failed to execute 'getEntriesByName' on 'Performance': 1 argument required, but only 0 present.");
    return filtered(timeline(), String(name), type === undefined ? undefined : String(type));
  });

  // User Timing.
  method(PP, 'mark', function mark(markName, markOptions) {
    if (arguments.length < 1) throw new TypeError("Failed to execute 'mark' on 'Performance': 1 argument required, but only 0 present.");
    const m = new PerformanceMark(markName, markOptions);
    queueEntry(m);
    N.stepMark(m.name);
    return m;
  });
  // https://w3c.github.io/user-timing/#convert-a-name-to-a-timestamp
  const MEASURE_ERR = "Failed to execute 'measure' on 'Performance': ";
  const navStamp = (name) => {
    if (name === 'navigationStart') return 0;
    // Attributes that are 0 in performance.timing (not happened yet, no
    // redirect, no unload) cannot be used.
    const empty = name in stamps ? stamps[name] === 0
      : name.startsWith('unload') || name.startsWith('redirect') || name === 'secureConnectionStart';
    if (empty) {
      throw new DOMException(`${MEASURE_ERR}'${name}' is empty: either the event hasn't happened yet, or it would provide cross-origin timing information.`, 'InvalidAccessError');
    }
    return name in stamps ? stamps[name] : 0;
  };
  // https://w3c.github.io/user-timing/#convert-a-mark-to-a-timestamp
  const markTime = (v) => {
    if (typeof v === 'number') {
      if (v < 0) throw new TypeError(`${MEASURE_ERR}'${v}' cannot have a negative time stamp.`);
      return v;
    }
    const name = String(v);
    if (isWindow() && (NAV_ATTRS.includes(name) || name === 'navigationStart')) return navStamp(name);
    const marks = buffers.get('mark');
    for (let i = marks.length - 1; i >= 0; i--) if (marks[i].name === name) return marks[i].startTime;
    throw new DOMException(`${MEASURE_ERR}The mark '${name}' does not exist.`, 'SyntaxError');
  };
  // https://w3c.github.io/user-timing/#dom-performance-measure
  method(PP, 'measure', function measure(measureName, startOrMeasureOptions, endMark) {
    if (arguments.length < 1) throw new TypeError(`${MEASURE_ERR}1 argument required, but only 0 present.`);
    const name = String(measureName);
    const so = startOrMeasureOptions;
    // A dictionary (PerformanceMeasureOptions) or a string / number.
    let opts = null;
    if (so !== undefined && so !== null && (typeof so === 'object' || typeof so === 'function')) {
      opts = { detail: so.detail, duration: so.duration, end: so.end, start: so.start };
      if (opts.duration !== undefined) opts.duration = Number(opts.duration);
      for (const k of ['end', 'start']) {
        if (opts[k] !== undefined && typeof opts[k] !== 'number') opts[k] = String(opts[k]);
      }
    }
    const nonEmpty = opts && (opts.start !== undefined || opts.end !== undefined || opts.duration !== undefined || opts.detail !== undefined);
    if (nonEmpty) {
      if (endMark !== undefined) throw new TypeError(`${MEASURE_ERR}If a non-empty PerformanceMeasureOptions object was passed, |end_mark| must not be passed.`);
      if (opts.start === undefined && opts.end === undefined) {
        throw new TypeError(`${MEASURE_ERR}If a non-empty PerformanceMeasureOptions object was passed, at least one of its 'start' or 'end' properties must be present.`);
      }
      if (opts.start !== undefined && opts.duration !== undefined && opts.end !== undefined) {
        throw new TypeError(`${MEASURE_ERR}If a non-empty PerformanceMeasureOptions object was passed, it must not have all of its 'start', 'duration', and 'end' properties defined`);
      }
    }
    let end;
    if (endMark !== undefined) end = markTime(typeof endMark === 'number' ? endMark : String(endMark));
    else if (nonEmpty && opts.end !== undefined) end = markTime(opts.end);
    else if (nonEmpty && opts.start !== undefined && opts.duration !== undefined) end = markTime(opts.start) + opts.duration;
    else end = now();
    let start;
    if (nonEmpty && opts.start !== undefined) start = markTime(opts.start);
    else if (nonEmpty && opts.duration !== undefined && opts.end !== undefined) start = end - opts.duration;
    else if (!opts && so !== undefined) start = markTime(typeof so === 'number' ? so : String(so));
    else if (so === null) start = markTime('null');
    else start = 0;
    const detail = nonEmpty ? cloneDetail(opts.detail) : null;
    const m = make(PerformanceMeasure, { measure: true, name, entryType: 'measure', startTime: start, duration: end - start, detail });
    queueEntry(m);
    return m;
  });
  const clear = (type) => function (name) {
    const buf = buffers.get(type);
    for (let i = buf.length - 1; i >= 0; i--) {
      if (name === undefined || buf[i].name === String(name)) buf.splice(i, 1);
    }
  };
  method(PP, 'clearMarks', clear('mark'));
  method(PP, 'clearMeasures', clear('measure'));

  // Resource Timing.
  method(PP, 'clearResourceTimings', function clearResourceTimings() {
    buffers.get('resource').length = 0;
  });
  method(PP, 'setResourceTimingBufferSize', function setResourceTimingBufferSize(maxSize) {
    if (arguments.length < 1) throw new TypeError("Failed to execute 'setResourceTimingBufferSize' on 'Performance': 1 argument required, but only 0 present.");
    let n = Number(maxSize);
    n = Number.isFinite(n) ? Math.trunc(n) % 4294967296 : 0;
    if (n < 0) n += 4294967296;
    resourceLimit = n;
  });
  {
    let handler = null;
    getter(PP, 'onresourcetimingbufferfull', function () { return handler; }, function (v) {
      if (handler) this.removeEventListener('resourcetimingbufferfull', handler);
      handler = typeof v === 'function' || (v !== null && typeof v === 'object') ? v : null;
      if (handler) this.addEventListener('resourcetimingbufferfull', handler);
    });
  }

  // Event Timing.
  getter(PP, 'eventCounts', function () { return eventCounts; });
  getter(PP, 'interactionCount', function () { return interactionCount; });

  // ------------------------------------------------------------ Navigation Timing
  if (isWindowRealm()) {
    // (The prelude runs before the document exists: DOMContentLoaded
    // bubbles to the window.)
    G.addEventListener('DOMContentLoaded', () => {
      if (!stamps.domInteractive) stamps.domInteractive = coarse(now());
      stamps.domContentLoadedEventStart = coarse(now());
      N.queueTask(() => { stamps.domContentLoadedEventEnd = coarse(now()); });
    });
    G.addEventListener('load', () => {
      if (!stamps.domComplete) stamps.domComplete = coarse(now());
      stamps.loadEventStart = coarse(now());
      N.queueTask(() => { stamps.loadEventEnd = coarse(now()); });
    });
    const nav = make(PerformanceNavigationTiming, {
      resource: true,
      navigation: true,
      name: G.location ? String(G.location.href) : '',
      entryType: 'navigation',
      startTime: 0,
      duration: 0,
      initiatorType: 'navigation',
      deliveryType: '',
      nextHopProtocol: '',
      workerStart: 0, redirectStart: 0, redirectEnd: 0, fetchStart: 0, domainLookupStart: 0, domainLookupEnd: 0,
      connectStart: 0, connectEnd: 0, secureConnectionStart: 0, requestStart: 0, firstInterimResponseStart: 0,
      finalResponseHeadersStart: 0, responseStart: 0, responseEnd: 0,
      transferSize: 0, encodedBodySize: 0, decodedBodySize: 0, responseStatus: 200,
      renderBlockingStatus: 'non-blocking', contentType: 'text/html', contentEncoding: '',
      serverTiming: [],
      unloadEventStart: 0, unloadEventEnd: 0,
      type: 'navigate', redirectCount: 0, activationStart: 0, criticalCHRestart: 0,
    });
    const navigation = E.get(nav);
    // The document's URL is known once it exists.
    N.queueTask(() => { if (G.location) navigation.name = String(G.location.href); });
    buffers.get('navigation').push(nav);

    // https://w3c.github.io/navigation-timing/#the-performancetiming-interface (epoch ms)
    const origin = () => perf.timeOrigin;
    class PerformanceTiming {
      constructor(token) { if (token !== TOKEN) illegal(); }
      get navigationStart() { return Math.round(origin()); }
      toJSON() { const o = {}; for (const k of ['navigationStart'].concat(NAV_ATTRS)) o[k] = this[k]; return o; }
    }
    for (const k of NAV_ATTRS) {
      getter(PerformanceTiming.prototype, k, function () {
        if (k in stamps) return stamps[k] ? Math.round(origin() + stamps[k]) : 0;
        if (k === 'domLoading') return Math.round(origin());
        if (k.startsWith('unload') || k.startsWith('redirect') || k === 'secureConnectionStart') return 0;
        return Math.round(origin() + (navigation[k] || 0));
      });
    }
    tag(PerformanceTiming, 'PerformanceTiming');
    class PerformanceNavigation {
      constructor(token) { if (token !== TOKEN) illegal(); }
      get type() { return 0; }
      get redirectCount() { return 0; }
      toJSON() { return { type: 0, redirectCount: 0 }; }
    }
    for (const [k, v] of [['TYPE_NAVIGATE', 0], ['TYPE_RELOAD', 1], ['TYPE_BACK_FORWARD', 2], ['TYPE_RESERVED', 255]]) {
      Object.defineProperty(PerformanceNavigation, k, { value: v, enumerable: true });
      Object.defineProperty(PerformanceNavigation.prototype, k, { value: v, enumerable: true });
    }
    tag(PerformanceNavigation, 'PerformanceNavigation');
    const timing = new PerformanceTiming(TOKEN);
    const navigationObj = new PerformanceNavigation(TOKEN);
    getter(PP, 'timing', function () { return timing; });
    getter(PP, 'navigation', function () { return navigationObj; });
    global('PerformanceTiming', PerformanceTiming);
    global('PerformanceNavigation', PerformanceNavigation);
  }
  function isWindowRealm() {
    return WINDOW;
  }

  // ------------------------------------------------------------ Resource Timing entries
  // Fetches of the page's scripts (fetch(), XMLHttpRequest) are timed
  // from the call to the response; elements' resources (images,
  // scripts, style sheets, frames) from their request, if it was noted,
  // to their load or error event.
  const loadTimes = new WeakMap();
  const baseURL = () => (G.document ? G.document.baseURI : G.location ? String(G.location.href) : undefined);
  const selfOrigin = () => (G.location ? G.location.origin : '');
  // https://w3c.github.io/resource-timing/#dfn-mark-resource-timing
  const addResource = (url, initiatorType, start, end, size, contentType, status) => {
    let href;
    try { href = new URL(url, baseURL()).href; } catch (e) { return; }
    if (!/^https?:/.test(href)) return;
    let sameOrigin = false;
    try { sameOrigin = new URL(href).origin === selfOrigin(); } catch (e) { /* opaque */ }
    const s = coarse(start);
    const e = coarse(Math.max(end, start));
    // Cross-origin resources (without Timing-Allow-Origin, which is not
    // visible here) expose no detailed timing and no sizes.
    const detail = (v) => (sameOrigin ? v : 0);
    const encoded = size > 0 ? size : 0;
    queueResource(make(PerformanceResourceTiming, {
      resource: true, name: href, entryType: 'resource', initiatorType, startTime: s, duration: e - s,
      deliveryType: '', nextHopProtocol: detail('http/1.1') || '', workerStart: 0, redirectStart: 0, redirectEnd: 0,
      fetchStart: s, domainLookupStart: detail(s), domainLookupEnd: detail(s), connectStart: detail(s), connectEnd: detail(s),
      secureConnectionStart: href.startsWith('https:') ? detail(s) : 0, requestStart: detail(s),
      firstInterimResponseStart: 0, finalResponseHeadersStart: detail(e), responseStart: detail(e), responseEnd: e,
      transferSize: sameOrigin ? encoded + 300 : 0, encodedBodySize: detail(encoded), decodedBodySize: detail(encoded),
      responseStatus: sameOrigin ? status || 200 : 0, renderBlockingStatus: 'non-blocking',
      contentType: sameOrigin ? contentType || '' : '', contentEncoding: '', serverTiming: [],
    }));
  };
  if (WINDOW && typeof G.fetch === 'function') {
    const original = G.fetch;
    const fetch = function fetch(input, init) {
      const start = now();
      let url;
      try { url = input instanceof Request ? input.url : String(input); } catch (e) { url = undefined; }
      const p = Reflect.apply(original, this, arguments);
      if (url !== undefined) {
        p.then((r) => {
          const len = Number(r.headers.get('content-length'));
          const type = (r.headers.get('content-type') || '').split(';')[0].trim();
          addResource(url, 'fetch', start, now(), Number.isFinite(len) ? len : 0, type, r.status);
        }, () => {});
      }
      return p;
    };
    Object.defineProperty(fetch, 'length', { value: original.length });
    const d = Object.getOwnPropertyDescriptor(G, 'fetch');
    if (d && 'value' in d) Object.defineProperty(G, 'fetch', Object.assign(d, { value: fetch }));
  }
  if (WINDOW && typeof G.XMLHttpRequest === 'function') {
    const XP = G.XMLHttpRequest.prototype;
    const open = XP.open;
    const send = XP.send;
    const urls = new WeakMap();
    if (typeof open === 'function' && typeof send === 'function') {
      const wrappedOpen = { open(method, url) { urls.set(this, url === undefined ? undefined : String(url)); return Reflect.apply(open, this, arguments); } }.open;
      const wrappedSend = { send(body) {
        const url = urls.get(this);
        if (url !== undefined) {
          const start = now();
          const xhr = this;
          const done = () => {
            xhr.removeEventListener('loadend', done);
            if (xhr.status === 0) return;
            const len = Number(xhr.getResponseHeader('content-length'));
            const type = (xhr.getResponseHeader('content-type') || '').split(';')[0].trim();
            addResource(url, 'xmlhttprequest', start, now(), Number.isFinite(len) ? len : 0, type, xhr.status);
          };
          xhr.addEventListener('loadend', done);
        }
        return Reflect.apply(send, this, arguments);
      } }.send;
      Object.defineProperty(wrappedOpen, 'length', { value: open.length });
      Object.defineProperty(wrappedSend, 'length', { value: send.length });
      method(XP, 'open', wrappedOpen);
      method(XP, 'send', wrappedSend);
    }
  }
  if (WINDOW) {
    const INITIATORS = { img: 'img', image: 'image', script: 'script', link: 'link', iframe: 'iframe', video: 'video', audio: 'audio', embed: 'embed', object: 'object', input: 'input', track: 'track' };
    const resourceURL = (el) => {
      switch (el.localName) {
        case 'img': return el.currentSrc || el.src;
        case 'link': return el.rel && /(^|\s)(stylesheet|preload|prefetch|icon|modulepreload)(\s|$)/i.test(el.rel) ? el.href : '';
        case 'script': case 'iframe': case 'embed': case 'track': case 'input': return el.src;
        case 'video': return el.currentSrc || el.poster;
        case 'audio': return el.currentSrc;
        case 'object': return el.data;
        case 'image': return el.href && el.href.baseVal !== undefined ? el.href.baseVal : '';
        default: return '';
      }
    };
    const loaded = (ev) => {
      const el = ev.target;
      if (!ev.isTrusted || !el || typeof el.localName !== 'string' || !(el.localName in INITIATORS)) return;
      const t = now();
      if (ev.type === 'load') loadTimes.set(el, t);
      const url = resourceURL(el);
      const start = N.loadStart(el);
      // (The clock is coarse, but a request takes time.)
      const end = start === undefined ? t : Math.max(t, start + 0.1);
      if (url) addResource(url, INITIATORS[el.localName], start === undefined ? t : start, end, 0, '', ev.type === 'load' ? 200 : 0);
    };
    G.addEventListener('load', loaded, true);
    G.addEventListener('error', loaded, true);
    // Inputs that end largest contentful paint (with keydown and
    // pointerdown, which Event Timing sees).
    G.addEventListener('wheel', (ev) => { if (ev.isTrusted) N.input(); }, { capture: true, passive: true });
  }

  // ------------------------------------------------------------ entries from the engine
  let firstInputDone = false;
  N.registerHook('timeline', function timeline(batch) {
    for (const d of batch) {
      switch (d[0]) {
        case 'paint':
          queueEntry(make(PerformancePaintTiming, { name: d[1], entryType: 'paint', startTime: coarse(d[2]), duration: 0 }));
          break;
        case 'lcp': {
          // [_, renderTime, loadTime, size, image, background URL, element]
          const el = typeof d[6] === 'number' ? N.node(d[6], false) : d[6];
          const renderTime = coarse(d[1]);
          let url = '';
          let loadTime = 0;
          if (d[4]) {
            if (d[5] !== null) {
              try { url = new URL(d[5], G.document.baseURI).href; } catch (e) { url = String(d[5]); }
            } else if (el) {
              url = el.currentSrc || el.src || (el.getAttribute && (el.getAttribute('poster') || el.getAttribute('href'))) || '';
            }
            // Data URLs are reported truncated to 100 characters.
            if (url.startsWith('data:') && url.length > 100) url = url.slice(0, 100);
            loadTime = coarse(loadTimes.get(el) || d[1]);
          }
          const id = el && typeof el.id === 'string' ? el.id : '';
          queueEntry(make(LargestContentfulPaint, {
            lcp: true, name: '', entryType: 'largest-contentful-paint', startTime: renderTime, duration: 0,
            renderTime, loadTime, size: d[3], id, url, element: d[6],
          }));
          break;
        }
        case 'layout-shift': {
          // [_, startTime, value, hadRecentInput, lastInputTime, sources]
          if (!wanted('layout-shift')) {
            // Neither buffered nor observed: only counted as dropped.
            dropped.set('layout-shift', dropped.get('layout-shift') + 1);
            break;
          }
          queueEntry(make(LayoutShift, {
            shift: true, name: '', entryType: 'layout-shift', startTime: coarse(d[1]), duration: 0,
            value: d[2], hadRecentInput: d[3], lastInputTime: coarse(d[4]), sources: null, rawSources: d[5],
          }));
          break;
        }
        case 'longtask': {
          // [_, startTime, duration, name, containerType, containerSrc, containerId, containerName]
          const a = make(TaskAttributionTiming, {
            taskattribution: true, name: 'unknown', entryType: 'taskattribution', startTime: 0, duration: 0,
            containerType: d[4], containerSrc: d[5], containerId: d[6], containerName: d[7],
          });
          queueEntry(make(PerformanceLongTaskTiming, {
            longtask: true, name: d[3], entryType: 'longtask', startTime: coarse(d[1]), duration: coarse(d[2]),
            attribution: Object.freeze([a]),
          }));
          break;
        }
        case 'event': {
          // [_, type, startTime, duration, processingStart, processingEnd, cancelable, target, interactionId, firstInput]
          const fields = {
            event: true, name: d[1], startTime: coarse(d[2]), duration: d[3],
            processingStart: coarse(d[4]), processingEnd: coarse(d[5]), cancelable: d[6], target: d[7], interactionId: d[8],
          };
          if (d[9] && !firstInputDone) {
            firstInputDone = true;
            queueEntry(make(PerformanceEventTiming, Object.assign({ entryType: 'first-input' }, fields)));
          }
          queueEntry(make(PerformanceEventTiming, Object.assign({ entryType: 'event' }, fields)));
          break;
        }
        case 'count':
          // [_, type, interactions, events]
          if (counts.has(d[1])) counts.set(d[1], counts.get(d[1]) + d[3]);
          interactionCount += d[2];
          break;
        default:
          break;
      }
    }
  });

  // ------------------------------------------------------------ globals
  for (const C of [PerformanceEntry, PerformanceMark, PerformanceMeasure, PerformanceServerTiming,
    PerformanceResourceTiming, PerformanceNavigationTiming, PerformancePaintTiming, LargestContentfulPaint,
    LayoutShiftAttribution, LayoutShift, TaskAttributionTiming, PerformanceLongTaskTiming, PerformanceEventTiming,
    EventCounts, PerformanceObserverEntryList, PerformanceObserver]) {
    for (const k of Object.getOwnPropertyNames(C.prototype)) {
      if (k === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, k);
      if (d.enumerable) continue;
      d.enumerable = true;
      Object.defineProperty(C.prototype, k, d);
    }
  }
  {
    const d = Object.getOwnPropertyDescriptor(PerformanceObserver, 'supportedEntryTypes');
    d.enumerable = true;
    Object.defineProperty(PerformanceObserver, 'supportedEntryTypes', d);
  }
  global('PerformanceEntry', PerformanceEntry);
  global('PerformanceMark', PerformanceMark);
  global('PerformanceMeasure', PerformanceMeasure);
  global('PerformanceServerTiming', PerformanceServerTiming);
  global('PerformanceResourceTiming', PerformanceResourceTiming);
  global('PerformanceObserver', PerformanceObserver);
  global('PerformanceObserverEntryList', PerformanceObserverEntryList);
  if (isWindowRealm()) {
    global('PerformanceNavigationTiming', PerformanceNavigationTiming);
    global('PerformancePaintTiming', PerformancePaintTiming);
    global('LargestContentfulPaint', LargestContentfulPaint);
    global('LayoutShift', LayoutShift);
    global('LayoutShiftAttribution', LayoutShiftAttribution);
    global('TaskAttributionTiming', TaskAttributionTiming);
    global('PerformanceLongTaskTiming', PerformanceLongTaskTiming);
    global('PerformanceEventTiming', PerformanceEventTiming);
    global('EventCounts', EventCounts);
  }
})
