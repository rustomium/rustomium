// HTMLMediaElement (see media.rs): the state lives in Rust; this layer is
// the WebIDL surface (MediaError, TimeRanges, the element's attributes and
// methods, argument checks and exceptions). Runs once per window realm and
// receives its natives as `N`.
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.HTMLMediaElement) return;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const TOKEN = {};
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const brand = (el) => {
    if (!(el instanceof G.HTMLMediaElement)) throw new TypeError('Illegal invocation');
    return el;
  };

  // ------------------------------------------------------------ MediaError
  // https://html.spec.whatwg.org/multipage/media.html#mediaerror
  const errorData = new WeakMap();
  class MediaError {
    constructor(token, code, message) {
      if (token !== TOKEN) illegal();
      errorData.set(this, { code, message });
    }
    get code() { return errorData.get(this).code; }
    get message() { return errorData.get(this).message; }
  }
  const CODES = { MEDIA_ERR_ABORTED: 1, MEDIA_ERR_NETWORK: 2, MEDIA_ERR_DECODE: 3, MEDIA_ERR_SRC_NOT_SUPPORTED: 4 };
  for (const k of Object.keys(CODES)) {
    Object.defineProperty(MediaError, k, { value: CODES[k], enumerable: true });
    Object.defineProperty(MediaError.prototype, k, { value: CODES[k], enumerable: true });
  }
  tag(MediaError, 'MediaError');
  global('MediaError', MediaError);

  // ------------------------------------------------------------ TimeRanges
  // https://html.spec.whatwg.org/multipage/media.html#time-ranges
  const rangeData = new WeakMap();
  class TimeRanges {
    constructor(token, flat) {
      if (token !== TOKEN) illegal();
      rangeData.set(this, flat);
    }
    get length() { return rangeData.get(this).length / 2; }
    start(index) {
      const f = rangeData.get(this);
      const i = Number(index) >>> 0;
      if (arguments.length < 1) throw new TypeError("Failed to execute 'start' on 'TimeRanges': 1 argument required.");
      if (i * 2 >= f.length) throw new DOMException(`The index provided (${index}) is greater than or equal to the maximum bound (${f.length / 2}).`, 'IndexSizeError');
      return f[i * 2];
    }
    end(index) {
      const f = rangeData.get(this);
      const i = Number(index) >>> 0;
      if (arguments.length < 1) throw new TypeError("Failed to execute 'end' on 'TimeRanges': 1 argument required.");
      if (i * 2 >= f.length) throw new DOMException(`The index provided (${index}) is greater than or equal to the maximum bound (${f.length / 2}).`, 'IndexSizeError');
      return f[i * 2 + 1];
    }
  }
  tag(TimeRanges, 'TimeRanges');
  global('TimeRanges', TimeRanges);

  // ------------------------------------------------------------ HTMLMediaElement
  // https://html.spec.whatwg.org/multipage/media.html#htmlmediaelement
  const P = G.HTMLMediaElement.prototype;
  const F = { network: 0, ready: 1, paused: 2, ended: 3, seeking: 4, time: 5, duration: 6, volume: 7,
    muted: 8, rate: 9, defaultRate: 10, pitch: 11, errorCode: 12, errorMessage: 13, currentSrc: 14 };
  const get = (el, f) => N.get(brand(el), f);
  const consts = { NETWORK_EMPTY: 0, NETWORK_IDLE: 1, NETWORK_LOADING: 2, NETWORK_NO_SOURCE: 3,
    HAVE_NOTHING: 0, HAVE_METADATA: 1, HAVE_CURRENT_DATA: 2, HAVE_FUTURE_DATA: 3, HAVE_ENOUGH_DATA: 4 };
  for (const k of Object.keys(consts)) {
    for (const o of [G.HTMLMediaElement, P]) {
      if (!Object.prototype.hasOwnProperty.call(o, k)) {
        Object.defineProperty(o, k, { value: consts[k], enumerable: true });
      }
    }
  }

  const errors = new WeakMap();
  getter(P, 'error', function () {
    const code = get(this, F.errorCode);
    if (!code) return null;
    const message = N.get(this, F.errorMessage);
    const cached = errors.get(this);
    if (cached && cached.code === code && cached.message === message) return cached;
    const e = new MediaError(TOKEN, code, message);
    errors.set(this, e);
    return e;
  });
  getter(P, 'networkState', function () { return get(this, F.network); });
  getter(P, 'readyState', function () { return get(this, F.ready); });
  getter(P, 'paused', function () { return get(this, F.paused); });
  getter(P, 'ended', function () { return get(this, F.ended); });
  getter(P, 'seeking', function () { return get(this, F.seeking); });
  getter(P, 'duration', function () { return get(this, F.duration); });
  getter(P, 'currentSrc', function () { return get(this, F.currentSrc); });
  getter(P, 'currentTime', function () { return get(this, F.time); }, function (v) {
    const t = Number(v);
    if (!Number.isFinite(t)) throw new TypeError("Failed to set the 'currentTime' property on 'HTMLMediaElement': The provided double value is non-finite.");
    N.seek(brand(this), t);
  });
  method(P, 'fastSeek', function fastSeek(time) {
    const t = Number(time);
    if (!Number.isFinite(t)) throw new TypeError("Failed to execute 'fastSeek' on 'HTMLMediaElement': The provided double value is non-finite.");
    N.seek(brand(this), t);
  });
  method(P, 'getStartDate', function getStartDate() { brand(this); return new Date(NaN); });
  getter(P, 'volume', function () { return get(this, F.volume); }, function (v) {
    const x = Number(v);
    if (!Number.isFinite(x)) throw new TypeError("Failed to set the 'volume' property on 'HTMLMediaElement': The provided double value is non-finite.");
    if (x < 0 || x > 1) throw new DOMException(`The volume provided (${x}) is outside the range [0, 1].`, 'IndexSizeError');
    N.setVolume(brand(this), x);
  });
  getter(P, 'muted', function () { return get(this, F.muted); }, function (v) { N.setMuted(brand(this), !!v); });
  const rateCheck = (name, x) => {
    if (!Number.isFinite(x)) throw new TypeError(`Failed to set the '${name}' property on 'HTMLMediaElement': The provided double value is non-finite.`);
    // Rates the player supports (negative rates are not supported).
    if (x !== 0 && (x < 0.0625 || x > 16)) throw new DOMException(`The provided playback rate (${x}) is not in the supported playback range.`, 'NotSupportedError');
  };
  getter(P, 'playbackRate', function () { return get(this, F.rate); }, function (v) {
    const x = Number(v);
    rateCheck('playbackRate', x);
    N.setRate(brand(this), x);
  });
  getter(P, 'defaultPlaybackRate', function () { return get(this, F.defaultRate); }, function (v) {
    const x = Number(v);
    rateCheck('defaultPlaybackRate', x);
    N.setDefaultRate(brand(this), x);
  });
  getter(P, 'preservesPitch', function () { return get(this, F.pitch); }, function (v) { N.setPitch(brand(this), !!v); });
  const ranges = (which) => function () { return new TimeRanges(TOKEN, N.ranges(brand(this), which)); };
  getter(P, 'buffered', ranges(0));
  getter(P, 'seekable', ranges(1));
  getter(P, 'played', ranges(2));
  method(P, 'play', function play() {
    const el = brand(this);
    return new Promise((resolve, reject) => N.play(el, resolve, reject));
  });
  method(P, 'pause', function pause() { N.pause(brand(this)); });
  method(P, 'load', function load() { N.load(brand(this)); });
  method(P, 'canPlayType', function canPlayType(type) {
    brand(this);
    if (arguments.length < 1) throw new TypeError("Failed to execute 'canPlayType' on 'HTMLMediaElement': 1 argument required, but only 0 present.");
    return N.canPlayType(String(type));
  });
  // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#cors-settings-attribute
  getter(P, 'crossOrigin', function () {
    const v = this.getAttribute('crossorigin');
    if (v === null) return null;
    return v.toLowerCase() === 'use-credentials' ? 'use-credentials' : 'anonymous';
  }, function (v) {
    if (v === null) this.removeAttribute('crossorigin'); else this.setAttribute('crossorigin', String(v));
  });
  // https://html.spec.whatwg.org/multipage/media.html#attr-media-preload
  // (missing and invalid value default: metadata, as in Chrome/Firefox).
  getter(P, 'preload', function () {
    const v = this.getAttribute('preload');
    if (v === null) return 'metadata';
    const l = v.toLowerCase();
    return l === 'none' || l === 'metadata' ? l : (l === '' || l === 'auto' ? 'auto' : 'metadata');
  }, function (v) { this.setAttribute('preload', String(v)); });
  // srcObject: a MediaSource or a MediaStream; defined with the media
  // source code below.

  // https://html.spec.whatwg.org/multipage/media.html#dom-video-videowidth
  if (G.HTMLVideoElement) {
    const V = G.HTMLVideoElement.prototype;
    const video = (el) => {
      if (!(el instanceof G.HTMLVideoElement)) throw new TypeError('Illegal invocation');
      return el;
    };
    getter(V, 'videoWidth', function () { return N.get(video(this), 15); });
    getter(V, 'videoHeight', function () { return N.get(video(this), 16); });

    // https://w3c.github.io/media-playback-quality/
    const qualityData = new WeakMap();
    class VideoPlaybackQuality {
      constructor(token, creationTime, total, dropped) {
        if (token !== TOKEN) illegal();
        qualityData.set(this, { creationTime, total, dropped });
      }
      get creationTime() { return qualityData.get(this).creationTime; }
      get totalVideoFrames() { return qualityData.get(this).total; }
      get droppedVideoFrames() { return qualityData.get(this).dropped; }
      get corruptedVideoFrames() { return 0; }
    }
    tag(VideoPlaybackQuality, 'VideoPlaybackQuality');
    global('VideoPlaybackQuality', VideoPlaybackQuality);
    const now = G.performance && G.performance.now ? () => G.performance.now() : () => 0;
    method(V, 'getVideoPlaybackQuality', function getVideoPlaybackQuality() {
      const el = video(this);
      return new VideoPlaybackQuality(TOKEN, now(), N.get(el, 17), N.get(el, 18));
    });

    // https://wicg.github.io/video-rvfc/ — requestVideoFrameCallback():
    // the callbacks run in the next rendering update after a new frame
    // was presented (the player reports presented frames while callbacks
    // wait: N.watchFrames), before animation frame callbacks of that
    // update would see it.
    const frameCallbacks = new WeakMap(); // video -> { next, callbacks, last }
    const waiting = new Set();
    let ticking = false;
    const report = (e) => {
      if (typeof G.reportError === 'function') G.reportError(e);
      else G.setTimeout(() => { throw e; }, 0);
    };
    const stopWatching = (el, s) => {
      waiting.delete(el);
      N.watchFrames(el, false);
      s.last = -1;
    };
    function frameTick(t) {
      ticking = false;
      for (const el of Array.from(waiting)) {
        const s = frameCallbacks.get(el);
        if (!s || s.callbacks.size === 0) { if (s) stopWatching(el, s); else waiting.delete(el); continue; }
        const p = N.presented(el);
        if (!p || p[0] === s.last) continue;
        s.last = p[0];
        const due = s.callbacks;
        s.callbacks = new Map();
        const meta = {
          presentationTime: Math.min(t, now() - p[4]),
          expectedDisplayTime: t + 1000 / 60,
          width: p[2],
          height: p[3],
          mediaTime: p[1],
          presentedFrames: p[0],
        };
        for (const cb of due.values()) {
          try { cb.call(undefined, t, Object.assign({}, meta)); } catch (e) { report(e); }
        }
        if (s.callbacks.size === 0) stopWatching(el, s);
      }
      if (waiting.size > 0 && !ticking) {
        ticking = true;
        G.requestAnimationFrame(frameTick);
      }
    }
    method(V, 'requestVideoFrameCallback', function requestVideoFrameCallback(callback) {
      const el = video(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'requestVideoFrameCallback' on 'HTMLVideoElement': 1 argument required, but only 0 present.");
      if (typeof callback !== 'function') throw new TypeError("Failed to execute 'requestVideoFrameCallback' on 'HTMLVideoElement': The callback provided as parameter 1 is not a function.");
      let s = frameCallbacks.get(el);
      if (!s) { s = { next: 0, callbacks: new Map(), last: -1 }; frameCallbacks.set(el, s); }
      const handle = ++s.next;
      s.callbacks.set(handle, callback);
      if (!waiting.has(el)) {
        waiting.add(el);
        // Only frames presented from now on count.
        const p = N.presented(el);
        s.last = p ? p[0] : -1;
        N.watchFrames(el, true);
      }
      if (!ticking) {
        ticking = true;
        G.requestAnimationFrame(frameTick);
      }
      return handle;
    });
    method(V, 'cancelVideoFrameCallback', function cancelVideoFrameCallback(handle) {
      const el = video(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'cancelVideoFrameCallback' on 'HTMLVideoElement': 1 argument required, but only 0 present.");
      const s = frameCallbacks.get(el);
      if (s) s.callbacks.delete(Number(handle) >>> 0);
    });
  }

  // ------------------------------------------------------------ text tracks
  // https://html.spec.whatwg.org/multipage/media.html#timed-text-tracks
  // TextTrack, TextTrackList, TextTrackCue / VTTCue, TextTrackCueList,
  // TrackEvent, HTMLTrackElement's track and readyState, textTracks and
  // addTextTrack(). WebVTT parsing and "time marches on" are native
  // (N.parseVtt, N.marches); the active cues of showing subtitles and
  // captions go to N.captions, which the engine paints over the video.
  // Cue positioning (line, position, size, align, regions) is stored but
  // not used for rendering yet: cues are drawn centred at the bottom.
  const later = G.setTimeout.bind(G);
  const clearLater = G.clearTimeout.bind(G);
  const dispatch = G.EventTarget.prototype.dispatchEvent;
  const fire = (target, e) => dispatch.call(target, typeof e === 'string' ? new Event(e) : e);
  const nativeFetch = G.fetch;
  const handlers = (proto, names) => {
    for (const n of names) {
      const slot = new WeakMap();
      getter(proto, 'on' + n, function () { return slot.has(this) ? slot.get(this).f : null; }, function (f) {
        const old = slot.get(this);
        if (old) this.removeEventListener(n, old.l);
        if (typeof f === 'function' || (f !== null && typeof f === 'object')) {
          const l = function (e) { return typeof f === 'function' ? f.call(this, e) : undefined; };
          slot.set(this, { f, l });
          this.addEventListener(n, l);
        } else slot.delete(this);
      });
    }
  };
  const KINDS = ['subtitles', 'captions', 'descriptions', 'chapters', 'metadata'];
  const MODES = ['disabled', 'hidden', 'showing'];

  // TrackEvent (https://html.spec.whatwg.org/multipage/media.html#trackevent)
  const trackOfEvent = new WeakMap();
  class TrackEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'TrackEvent': 1 argument required, but only 0 present.");
      super(type, init);
      const t = init && init.track !== undefined ? init.track : null;
      if (t !== null && !(t instanceof TextTrack)) throw new TypeError("Failed to construct 'TrackEvent': The provided value is not of type '(AudioTrack or TextTrack or VideoTrack)'.");
      trackOfEvent.set(this, t);
    }
    get track() { return trackOfEvent.has(this) ? trackOfEvent.get(this) : null; }
  }
  tag(TrackEvent, 'TrackEvent');

  // Live lists with index properties (TextTrackList, TextTrackCueList).
  const setIndices = (obj, items, prev) => {
    for (let i = 0; i < items.length; i++) {
      Object.defineProperty(obj, i, { value: items[i], configurable: true, enumerable: true, writable: false });
    }
    for (let i = items.length; i < prev; i++) delete obj[i];
  };

  // TextTrackCueList
  const cueListData = new WeakMap();
  class TextTrackCueList {
    constructor(token) {
      if (token !== TOKEN) illegal();
      cueListData.set(this, { items: [] });
    }
    get length() { return cueListData.get(this).items.length; }
    getCueById(id) {
      const s = String(id);
      if (s === '') return null;
      return cueListData.get(this).items.find((c) => cueData.get(c).id === s) || null;
    }
  }
  tag(TextTrackCueList, 'TextTrackCueList');
  const setCueList = (list, items) => {
    const d = cueListData.get(list);
    const prev = d.items.length;
    d.items = items;
    setIndices(list, items, prev);
  };

  // TextTrackCue, VTTCue
  const cueData = new WeakMap();
  let cueSeq = 0;
  class TextTrackCue extends EventTarget {
    constructor() {
      if (new.target === TextTrackCue) illegal();
      super();
    }
    get track() { const d = cueData.get(this); return d ? d.track : null; }
    get id() { return cueData.get(this).id; }
    set id(v) { cueData.get(this).id = String(v); }
    get startTime() { return cueData.get(this).start; }
    set startTime(v) { setTime(this, 'start', v, 'startTime'); }
    get endTime() { return cueData.get(this).end; }
    set endTime(v) { setTime(this, 'end', v, 'endTime'); }
    get pauseOnExit() { return cueData.get(this).pauseOnExit; }
    set pauseOnExit(v) { cueData.get(this).pauseOnExit = !!v; }
  }
  handlers(TextTrackCue.prototype, ['enter', 'exit']);
  tag(TextTrackCue, 'TextTrackCue');
  const setTime = (cue, key, v, name) => {
    const d = cueData.get(cue);
    if (!d) throw new TypeError('Illegal invocation');
    const x = Number(v);
    if (!Number.isFinite(x)) throw new TypeError(`Failed to set the '${name}' property on 'TextTrackCue': The provided double value is non-finite.`);
    if (d[key] === x) return;
    d[key] = x;
    if (d.track) {
      const t = trackData.get(d.track);
      sortCues(t);
      changed(t);
    }
  };
  const AUTO = 'auto';
  const pick = (d, key, v, allowed) => { const s = String(v); if (allowed.includes(s)) d[key] = s; };
  class VTTCue extends TextTrackCue {
    constructor(startTime, endTime, text) {
      if (arguments.length < 3) throw new TypeError(`Failed to construct 'VTTCue': 3 arguments required, but only ${arguments.length} present.`);
      const start = Number(startTime);
      const end = Number(endTime);
      if (!Number.isFinite(start) || !Number.isFinite(end)) throw new TypeError("Failed to construct 'VTTCue': The provided double value is non-finite.");
      super();
      cueData.set(this, {
        id: '', start, end, text: String(text), pauseOnExit: false, track: null, active: false, seq: ++cueSeq,
        vertical: '', snapToLines: true, line: AUTO, lineAlign: 'start', position: AUTO,
        positionAlign: 'auto', size: 100, align: 'center', region: null,
      });
    }
    get text() { return cueData.get(this).text; }
    set text(v) {
      const d = cueData.get(this);
      d.text = String(v);
      if (d.track && d.active) render(trackData.get(d.track).media);
    }
    get vertical() { return cueData.get(this).vertical; }
    set vertical(v) { pick(cueData.get(this), 'vertical', v, ['', 'rl', 'lr']); }
    get snapToLines() { return cueData.get(this).snapToLines; }
    set snapToLines(v) { cueData.get(this).snapToLines = !!v; }
    get line() { return cueData.get(this).line; }
    set line(v) {
      const d = cueData.get(this);
      if (v === AUTO) { d.line = AUTO; return; }
      const x = Number(v);
      if (!Number.isFinite(x)) throw new TypeError("Failed to set the 'line' property on 'VTTCue': The provided value is not of type '(double or AutoKeyword)'.");
      d.line = x;
    }
    get lineAlign() { return cueData.get(this).lineAlign; }
    set lineAlign(v) { pick(cueData.get(this), 'lineAlign', v, ['start', 'center', 'end']); }
    get position() { return cueData.get(this).position; }
    set position(v) {
      const d = cueData.get(this);
      if (v === AUTO) { d.position = AUTO; return; }
      const x = Number(v);
      if (!(x >= 0 && x <= 100)) throw new DOMException(`The provided double value (${x}) is outside the range [0, 100].`, 'IndexSizeError');
      d.position = x;
    }
    get positionAlign() { return cueData.get(this).positionAlign; }
    set positionAlign(v) { pick(cueData.get(this), 'positionAlign', v, ['line-left', 'center', 'line-right', 'auto']); }
    get size() { return cueData.get(this).size; }
    set size(v) {
      const x = Number(v);
      if (!(x >= 0 && x <= 100)) throw new DOMException(`The provided double value (${x}) is outside the range [0, 100].`, 'IndexSizeError');
      cueData.get(this).size = x;
    }
    get align() { return cueData.get(this).align; }
    set align(v) { pick(cueData.get(this), 'align', v, ['start', 'center', 'end', 'left', 'right']); }
    get region() { return cueData.get(this).region; }
    set region(v) { if (v === null) cueData.get(this).region = null; }
    getCueAsHTML() {
      // Plain text (cue markup is not turned into nodes yet).
      const f = G.document.createDocumentFragment();
      f.appendChild(G.document.createTextNode(N.plainCueText(cueData.get(this).text)));
      return f;
    }
  }
  tag(VTTCue, 'VTTCue');

  // TextTrack
  const trackData = new WeakMap();
  // Cues sort by start time, then end time (later first), then age.
  const cueOrder = (a, b) => {
    const x = cueData.get(a);
    const y = cueData.get(b);
    return x.start - y.start || y.end - x.end || x.seq - y.seq;
  };
  const sortCues = (t) => t.cues.sort(cueOrder);
  class TextTrack extends EventTarget {
    constructor(token, init) {
      if (token !== TOKEN) illegal();
      super();
      const cueList = new TextTrackCueList(TOKEN);
      const activeList = new TextTrackCueList(TOKEN);
      trackData.set(this, Object.assign({
        kind: 'subtitles', label: '', language: '', id: '', mode: 'disabled', cues: [], cueList, activeList,
        media: null, el: null, ready: 0, inList: false, self: this,
      }, init));
    }
    get kind() {
      const t = trackData.get(this);
      return t.el ? trackKind(t.el) : t.kind;
    }
    get label() {
      const t = trackData.get(this);
      return t.el ? (t.el.getAttribute('label') || '') : t.label;
    }
    get language() {
      const t = trackData.get(this);
      return t.el ? (t.el.getAttribute('srclang') || '') : t.language;
    }
    get id() {
      const t = trackData.get(this);
      return t.el ? (t.el.getAttribute('id') || '') : t.id;
    }
    get inBandMetadataTrackDispatchType() { return ''; }
    get mode() { return trackData.get(this).mode; }
    set mode(v) {
      const t = trackData.get(this);
      const m = String(v);
      if (!MODES.includes(m) || m === t.mode) return;
      setMode(t, m);
    }
    get cues() {
      const t = trackData.get(this);
      return t.mode === 'disabled' ? null : t.cueList;
    }
    get activeCues() {
      const t = trackData.get(this);
      return t.mode === 'disabled' ? null : t.activeList;
    }
    addCue(cue) {
      const t = trackData.get(this);
      if (!(cue instanceof TextTrackCue) || !cueData.has(cue)) throw new TypeError("Failed to execute 'addCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.");
      const c = cueData.get(cue);
      if (c.track === this) {
        const i = t.cues.indexOf(cue);
        if (i >= 0) t.cues.splice(i, 1);
      } else if (c.track) {
        const old = trackData.get(c.track);
        const i = old.cues.indexOf(cue);
        if (i >= 0) old.cues.splice(i, 1);
        c.active = false;
        changed(old);
      }
      c.track = this;
      t.cues.push(cue);
      sortCues(t);
      changed(t);
    }
    removeCue(cue) {
      const t = trackData.get(this);
      if (!(cue instanceof TextTrackCue) || !cueData.has(cue)) throw new TypeError("Failed to execute 'removeCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.");
      const i = t.cues.indexOf(cue);
      if (i < 0) throw new DOMException("Failed to execute 'removeCue' on 'TextTrack': The specified cue is not listed in the TextTrack's list of cues.", 'NotFoundError');
      t.cues.splice(i, 1);
      const c = cueData.get(cue);
      c.track = null;
      c.active = false;
      changed(t);
    }
  }
  handlers(TextTrack.prototype, ['cuechange']);
  tag(TextTrack, 'TextTrack');

  // A track's cues changed: its cue list, and the media element's state.
  function changed(t) {
    setCueList(t.cueList, t.cues.slice());
    if (t.media) marches(t.media, false);
    else setCueList(t.activeList, t.cues.filter((c) => cueData.get(c).active));
  }

  // TextTrackList
  const listData = new WeakMap();
  class TextTrackList extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
      listData.set(this, { items: [] });
    }
    get length() { return listData.get(this).items.length; }
    getTrackById(id) {
      const s = String(id);
      return listData.get(this).items.find((t) => t.id === s) || null;
    }
  }
  handlers(TextTrackList.prototype, ['change', 'addtrack', 'removetrack']);
  tag(TextTrackList, 'TextTrackList');

  // Per media element: its list, tracks from <track> children and from
  // addTextTrack(), the last position seen, the next-cue timer.
  const mediaData = new WeakMap();
  const mediaOf = (el) => {
    let m = mediaData.get(el);
    if (!m) {
      m = { list: new TextTrackList(TOKEN), fromElements: [], added: [], last: 0, timer: 0, selected: false, selecting: false };
      mediaData.set(el, m);
    }
    return m;
  };
  const tracksOf = (m) => m.fromElements.concat(m.added);

  // <track>: its text track (one per element, made on first use).
  const elementTracks = new WeakMap();
  const trackKind = (el) => {
    const v = el.getAttribute('kind');
    if (v === null) return 'subtitles';
    const l = v.toLowerCase();
    return KINDS.includes(l) ? l : 'metadata';
  };
  const trackOfElement = (el) => {
    let t = elementTracks.get(el);
    if (!t) {
      t = new TextTrack(TOKEN, { el });
      elementTracks.set(el, t);
    }
    return t;
  };

  // The list of the element's tracks changed: <track> children first (tree
  // order), then addTextTrack() tracks.
  function syncTracks(el) {
    const m = mediaOf(el);
    const now = N.trackChildren(el).map(trackOfElement);
    const before = tracksOf(m);
    m.fromElements = now;
    const after = tracksOf(m);
    const list = m.list;
    const d = listData.get(list);
    const prev = d.items.length;
    d.items = after;
    setIndices(list, after, prev);
    let added = false;
    for (const t of before) {
      if (after.includes(t)) continue;
      const td = trackData.get(t);
      td.inList = false;
      td.media = null;
      for (const c of td.cues) cueData.get(c).active = false;
      setCueList(td.activeList, []);
      later(() => fire(list, new TrackEvent('removetrack', { track: t })), 0);
    }
    for (const t of after) {
      if (before.includes(t)) continue;
      const td = trackData.get(t);
      td.inList = true;
      td.media = el;
      added = true;
      later(() => fire(list, new TrackEvent('addtrack', { track: t })), 0);
      // A <track> whose mode is already enabled starts loading.
      if (td.el && td.mode !== 'disabled' && td.ready === 0) loadTrack(td);
    }
    if (after.length) N.tracksActive(el);
    if (added && !m.selected && !m.selecting) {
      m.selecting = true;
      later(() => { m.selecting = false; autoSelect(el); }, 0);
    }
    if (added || before.length !== after.length) marches(el, false);
  }

  // "Honor user preferences for automatic text track selection" (no user
  // preferences yet): the first default subtitles or captions track shows,
  // default chapters and metadata tracks are hidden.
  function autoSelect(el) {
    const m = mediaOf(el);
    if (m.selected) return;
    m.selected = true;
    const tracks = tracksOf(m).map((t) => trackData.get(t));
    const isDefault = (t) => t.el && t.el.hasAttribute('default');
    const text = tracks.filter((t) => ['subtitles', 'captions'].includes(t.self.kind));
    if (!text.some((t) => t.mode === 'showing')) {
      const d = text.find((t) => isDefault(t) && t.mode === 'disabled');
      if (d) setMode(d, 'showing');
    }
    for (const t of tracks) {
      if (['chapters', 'metadata'].includes(t.self.kind) && isDefault(t) && t.mode === 'disabled') setMode(t, 'hidden');
    }
  }

  function setMode(t, mode) {
    t.mode = mode;
    if (mode === 'disabled') {
      for (const c of t.cues) cueData.get(c).active = false;
      setCueList(t.activeList, []);
    } else {
      setCueList(t.cueList, t.cues.slice());
      if (t.el && t.ready === 0 && t.inList) loadTrack(t);
    }
    if (t.media) {
      const list = mediaOf(t.media).list;
      later(() => fire(list, 'change'), 0);
      marches(t.media, false);
    }
  }

  // "Start the track processing model": fetch the WebVTT file (CORS per the
  // media element's crossorigin, same-origin without it), parse it, add
  // its cues, then `load` (or `error`) at the <track>.
  function loadTrack(t) {
    const el = t.el;
    const media = t.media;
    if (!el || !media) return;
    t.ready = 1;
    const gen = (t.gen = (t.gen || 0) + 1);
    const fail = () => {
      if (t.gen !== gen) return;
      t.ready = 3;
      fire(el, 'error');
    };
    const url = el.getAttribute('src') === null ? '' : el.src;
    if (!url || !N.allowed(url, 'media-src')) { later(fail, 0); return; }
    const co = media.getAttribute('crossorigin');
    const init = co === null
      ? { mode: 'same-origin', credentials: 'include' }
      : { mode: 'cors', credentials: co.toLowerCase() === 'use-credentials' ? 'include' : 'same-origin' };
    let request;
    try { request = nativeFetch.call(G, url, init); } catch (e) { later(fail, 0); return; }
    request.then((r) => {
      if (!r.ok) throw new Error('track fetch failed');
      return r.arrayBuffer();
    }).then((buf) => {
      if (t.gen !== gen) return;
      const flat = N.parseVtt(buf);
      if (!flat) { fail(); return; }
      for (let i = 0; i + 12 < flat.length; i += 13) {
        const cue = new VTTCue(flat[i + 1], flat[i + 2], flat[i + 3]);
        const c = cueData.get(cue);
        Object.assign(c, {
          id: flat[i], vertical: flat[i + 4], line: flat[i + 5], snapToLines: flat[i + 6], lineAlign: flat[i + 7],
          position: flat[i + 8], positionAlign: flat[i + 9], size: flat[i + 10], align: flat[i + 11], track: t.self,
        });
        t.cues.push(cue);
      }
      sortCues(t);
      t.ready = 2;
      if (t.mode !== 'disabled') setCueList(t.cueList, t.cues.slice());
      if (t.media) marches(t.media, false);
      fire(el, 'load');
    }).catch(fail);
  }

  // A <track>'s src changed: its cues from the old file go, and it loads
  // again if enabled.
  function srcChanged(el) {
    const t = elementTracks.get(el);
    if (!t) return;
    const td = trackData.get(t);
    td.gen = (td.gen || 0) + 1;
    for (const c of td.cues) { const d = cueData.get(c); d.track = null; d.active = false; }
    td.cues = [];
    td.ready = 0;
    setCueList(td.cueList, []);
    setCueList(td.activeList, []);
    if (td.media) marches(td.media, false);
    if (td.mode !== 'disabled' && td.inList) loadTrack(td);
  }

  // "Time marches on" (N.marches) for the element's enabled tracks, then
  // the events (as a task) and the cues shown.
  function marches(el, normal) {
    const m = mediaOf(el);
    const now = N.get(el, F.time);
    const tracks = tracksOf(m).map((t) => trackData.get(t)).filter((t) => t.mode !== 'disabled');
    const flat = [];
    const refs = [];
    for (const t of tracks) {
      for (const c of t.cues) {
        const d = cueData.get(c);
        flat.push(d.start, d.end, d.active ? 1 : 0);
        refs.push([c, t]);
      }
    }
    const r = N.marches(flat, m.last, now, normal);
    m.last = now;
    if (r) {
      const [active, events] = r;
      refs.forEach(([c], i) => { cueData.get(c).active = active[i]; });
      const affected = [];
      for (const t of tracks) setCueList(t.activeList, t.cues.filter((c) => cueData.get(c).active));
      const queued = [];
      for (let i = 0; i + 2 < events.length; i += 3) {
        const [cue, t] = refs[events[i + 1]];
        queued.push([cue, events[i + 2] ? 'enter' : 'exit']);
        if (!affected.includes(t)) affected.push(t);
      }
      affected.sort((a, b) => tracks.indexOf(a) - tracks.indexOf(b));
      later(() => {
        for (const [cue, type] of queued) fire(cue, type);
        for (const t of affected) {
          fire(t.self, 'cuechange');
          if (t.el) fire(t.el, 'cuechange');
        }
      }, 0);
    }
    render(el);
    schedule(el, m, tracks, now);
  }

  // While playing, run again at the next cue boundary (between the
  // player's time updates).
  function schedule(el, m, tracks, now) {
    if (m.timer) { clearLater(m.timer); m.timer = 0; }
    if (N.get(el, F.paused) || N.get(el, F.seeking) || N.get(el, F.ready) < 3) return;
    let next = Infinity;
    for (const t of tracks) {
      for (const c of t.cues) {
        const d = cueData.get(c);
        const b = d.start > now ? d.start : (d.end > now ? d.end : Infinity);
        if (b < next) next = b;
      }
    }
    const rate = N.get(el, F.rate) || 1;
    const delay = (next - now) / rate * 1000;
    if (delay < 30000) m.timer = later(() => { m.timer = 0; marches(el, true); }, Math.max(0, delay) + 1);
  }

  // The cue text a <video> shows: active cues of showing subtitles and
  // captions.
  function render(el) {
    if (!el || !(G.HTMLVideoElement && el instanceof G.HTMLVideoElement)) return;
    const texts = [];
    for (const t of tracksOf(mediaOf(el))) {
      const d = trackData.get(t);
      if (d.mode !== 'showing' || !['subtitles', 'captions'].includes(t.kind)) continue;
      for (const c of d.cues) {
        const x = cueData.get(c);
        if (x.active) texts.push(x.text);
      }
    }
    N.captions(el, texts);
  }

  N.setTrackHook((kind, node, arg) => {
    if (kind === 0) marches(node, !!arg);
    else if (kind === 1) syncTracks(node);
    else if (kind === 2) srcChanged(node);
  });

  getter(P, 'textTracks', function () {
    const el = brand(this);
    syncTracks(el);
    return mediaOf(el).list;
  });
  method(P, 'addTextTrack', function addTextTrack(kind, label, language) {
    const el = brand(this);
    if (arguments.length < 1) throw new TypeError("Failed to execute 'addTextTrack' on 'HTMLMediaElement': 1 argument required, but only 0 present.");
    const k = String(kind);
    if (!KINDS.includes(k)) throw new TypeError(`Failed to execute 'addTextTrack' on 'HTMLMediaElement': The provided value '${k}' is not a valid enum value of type TextTrackKind.`);
    const m = mediaOf(el);
    syncTracks(el);
    const t = new TextTrack(TOKEN, {
      kind: k, label: label === undefined ? '' : String(label), language: language === undefined ? '' : String(language),
      mode: 'hidden', ready: 2, media: el, inList: true,
    });
    m.added.push(t);
    const all = tracksOf(m);
    const d = listData.get(m.list);
    const prev = d.items.length;
    d.items = all;
    setIndices(m.list, all, prev);
    N.tracksActive(el);
    later(() => fire(m.list, new TrackEvent('addtrack', { track: t })), 0);
    return t;
  });

  if (G.HTMLTrackElement) {
    const T = G.HTMLTrackElement.prototype;
    const tr = (el) => {
      if (!(el instanceof G.HTMLTrackElement)) throw new TypeError('Illegal invocation');
      return el;
    };
    const RS = { NONE: 0, LOADING: 1, LOADED: 2, ERROR: 3 };
    for (const k of Object.keys(RS)) {
      for (const o of [G.HTMLTrackElement, T]) {
        if (!Object.prototype.hasOwnProperty.call(o, k)) Object.defineProperty(o, k, { value: RS[k], enumerable: true });
      }
    }
    getter(T, 'kind', function () { return trackKind(tr(this)); }, function (v) { tr(this).setAttribute('kind', String(v)); });
    getter(T, 'readyState', function () { return trackData.get(trackOfElement(tr(this))).ready; });
    getter(T, 'track', function () { return trackOfElement(tr(this)); });
  }

  global('TrackEvent', TrackEvent);
  global('TextTrack', TextTrack);
  global('TextTrackList', TextTrackList);
  global('TextTrackCue', TextTrackCue);
  global('TextTrackCueList', TextTrackCueList);
  global('VTTCue', VTTCue);

  // The fullscreen button of `<video controls>` (the click is the user
  // gesture the Fullscreen API asks for). The API's methods are looked up
  // when the button is used: the browser prelude defines them later.
  const DP = G.Document && G.Document.prototype;
  const EP = G.Element && G.Element.prototype;
  const fs = {
    request: EP && Object.getOwnPropertyDescriptor(EP, 'requestFullscreen'),
    exit: DP && Object.getOwnPropertyDescriptor(DP, 'exitFullscreen'),
    element: DP && Object.getOwnPropertyDescriptor(DP, 'fullscreenElement'),
  };
  const own = (o, name, cached) => cached || (o && Object.getOwnPropertyDescriptor(o, name));
  N.setFullscreenToggle((el) => {
    fs.request = own(EP, 'requestFullscreen', fs.request);
    fs.exit = own(DP, 'exitFullscreen', fs.exit);
    fs.element = own(DP, 'fullscreenElement', fs.element);
    if (!fs.request || !fs.exit || !fs.element) return;
    const doc = el.ownerDocument || G.document;
    const current = fs.element.get.call(doc);
    const p = current === el ? fs.exit.value.call(doc) : fs.request.value.call(el);
    if (p && typeof p.catch === 'function') p.catch(() => {});
  });

  // ------------------------------------------------------------ Media Source Extensions
  // https://w3c.github.io/media-source/ — MediaSource, SourceBuffer,
  // SourceBufferList, URL.createObjectURL(mediaSource) and srcObject. The
  // script-visible state lives here; appended bytes go to the media
  // process (N.mseSend), which parses them, runs the coded frame
  // processing and answers with reports (the 'report' hook) carrying each
  // buffer's ranges, the duration and the end of appends and removals.
  // Events the API itself starts are fired from a microtask (after the
  // current script); events of reports are fired in the report's task.
  const task = (f) => G.queueMicrotask ? G.queueMicrotask(f) : Promise.resolve().then(f);
  // RUSTOMIUM_MEDIA_LOG: the errors the API throws go to the console.
  const debug = N.mediaLog();
  const domError = (message, name) => {
    if (debug) N.debugLog(`throw ${name}: ${message}`);
    return new DOMException(message, name);
  };
  // The state tables are the page's, shared by its realms: a page may
  // create a MediaSource in one realm and use another realm's URL or
  // media element with it.
  const shared = N.mseShared() || N.mseShared({ ms: new WeakMap(), sb: new WeakMap(), list: new WeakMap() });
  const msData = shared.ms;
  const sbData = shared.sb;
  const listData2 = shared.list;
  const isMs = (v) => v !== null && typeof v === 'object' && msData.has(v);
  const msOf = (o) => {
    const d = msData.get(o);
    if (!d) throw new TypeError('Illegal invocation');
    return d;
  };
  const sbOf = (o) => {
    const d = sbData.get(o);
    if (!d) throw new TypeError('Illegal invocation');
    return d;
  };
  const K = { add: 0, removeBuffer: 1, append: 2, abort: 3, remove: 4, mode: 5, offset: 6, window: 7, changeType: 8, duration: 9, eos: 10, live: 11 };

  class SourceBufferList extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
      listData2.set(this, { items: [] });
    }
    get length() { return listData2.get(this).items.length; }
  }
  handlers(SourceBufferList.prototype, ['addsourcebuffer', 'removesourcebuffer']);
  tag(SourceBufferList, 'SourceBufferList');
  const listSet = (list, items) => {
    const d = listData2.get(list);
    const prev = d.items.length;
    d.items = items;
    setIndices(list, items, prev);
  };

  const anyUpdating = (d) => listData2.get(d.list).items.some((sb) => sbData.get(sb).updating);
  // Appending or removing in an ended media source opens it again.
  const reopen = (ms, d) => {
    if (d.readyState === 'ended') {
      d.readyState = 'open';
      task(() => fire(ms, 'sourceopen'));
    }
  };
  const send = (d, ...args) => (d.el ? N.mseSend(d.el, ...args) : false);

  class MediaSource extends EventTarget {
    constructor() {
      super();
      msData.set(this, {
        readyState: 'closed', duration: NaN, list: new SourceBufferList(TOKEN), active: new SourceBufferList(TOKEN),
        el: null, nextId: 1, durSeq: 0, durAck: 0, live: null,
      });
    }
    get sourceBuffers() { return msOf(this).list; }
    get activeSourceBuffers() { return msOf(this).active; }
    get readyState() { return msOf(this).readyState; }
    get duration() {
      const d = msOf(this);
      return d.readyState === 'closed' ? NaN : d.duration;
    }
    set duration(v) {
      const d = msOf(this);
      const x = Number(v);
      if (Number.isNaN(x) || x < 0) throw new TypeError(`Failed to set the 'duration' property on 'MediaSource': The value provided (${v}) is negative or NaN.`);
      if (d.readyState !== 'open') throw domError("Failed to set the 'duration' property on 'MediaSource': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      if (anyUpdating(d)) throw domError("Failed to set the 'duration' property on 'MediaSource': The 'updating' attribute is true on one or more of this MediaSource's SourceBuffers.", 'InvalidStateError');
      const highest = Math.max(0, ...listData2.get(d.list).items.map((sb) => sbData.get(sb).highest));
      if (x < highest) throw domError(`Failed to set the 'duration' property on 'MediaSource': Setting duration below highest presentation timestamp of any buffered coded frames is disallowed. Instead, first do asynchronous remove(newDuration, oldDuration) on all sourceBuffers, where newDuration < oldDuration.`, 'InvalidStateError');
      if (x === d.duration) return;
      d.duration = x;
      d.durSeq++;
      send(d, K.duration, x, d.durSeq);
    }
    addSourceBuffer(type) {
      const d = msOf(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'addSourceBuffer' on 'MediaSource': 1 argument required, but only 0 present.");
      const t = String(type);
      if (t === '') throw new TypeError("Failed to execute 'addSourceBuffer' on 'MediaSource': The type provided is empty.");
      if (!N.isTypeSupported(t)) throw domError(`Failed to execute 'addSourceBuffer' on 'MediaSource': The type provided ('${t}') is unsupported.`, 'NotSupportedError');
      if (d.readyState !== 'open') throw domError("Failed to execute 'addSourceBuffer' on 'MediaSource': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      const items = listData2.get(d.list).items;
      // One buffer per kind of track (and after the metadata, none).
      const ready = d.el ? N.get(d.el, F.ready) : 0;
      if (items.length >= 4 || ready > 0) throw domError("Failed to execute 'addSourceBuffer' on 'MediaSource': This MediaSource has reached the limit of SourceBuffer objects it can handle. No additional SourceBuffer objects may be added.", 'QuotaExceededError');
      const sb = new SourceBuffer(TOKEN, this, d.nextId++, t);
      send(d, K.add, sbData.get(sb).id, t);
      listSet(d.list, items.concat([sb]));
      listSet(d.active, listData2.get(d.active).items.concat([sb]));
      task(() => fire(d.list, 'addsourcebuffer'));
      task(() => fire(d.active, 'addsourcebuffer'));
      return sb;
    }
    removeSourceBuffer(sb) {
      const d = msOf(this);
      if (!sbData.has(sb)) throw new TypeError("Failed to execute 'removeSourceBuffer' on 'MediaSource': parameter 1 is not of type 'SourceBuffer'.");
      const items = listData2.get(d.list).items;
      if (!items.includes(sb)) throw domError("Failed to execute 'removeSourceBuffer' on 'MediaSource': The SourceBuffer provided is not contained in this MediaSource.", 'NotFoundError');
      const b = sbData.get(sb);
      if (b.updating) {
        b.updating = false;
        b.pending = null;
        task(() => { fire(sb, 'abort'); fire(sb, 'updateend'); });
      }
      b.removed = true;
      send(d, K.removeBuffer, b.id);
      listSet(d.list, items.filter((x) => x !== sb));
      const act = listData2.get(d.active).items;
      if (act.includes(sb)) {
        listSet(d.active, act.filter((x) => x !== sb));
        task(() => fire(d.active, 'removesourcebuffer'));
      }
      task(() => fire(d.list, 'removesourcebuffer'));
    }
    endOfStream(error) {
      const d = msOf(this);
      if (d.readyState !== 'open') throw domError("Failed to execute 'endOfStream' on 'MediaSource': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      if (anyUpdating(d)) throw domError("Failed to execute 'endOfStream' on 'MediaSource': The 'updating' attribute is true on one or more of this MediaSource's SourceBuffers.", 'InvalidStateError');
      if (error !== undefined && error !== 'network' && error !== 'decode') throw new TypeError(`Failed to execute 'endOfStream' on 'MediaSource': The provided value '${error}' is not a valid enum value of type EndOfStreamError.`);
      endOfStream(this, d, error);
    }
    setLiveSeekableRange(start, end) {
      const d = msOf(this);
      if (d.readyState !== 'open') throw domError("Failed to execute 'setLiveSeekableRange' on 'MediaSource': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      const s = Number(start);
      const e = Number(end);
      if (!Number.isFinite(s) || !Number.isFinite(e)) throw new TypeError("Failed to execute 'setLiveSeekableRange' on 'MediaSource': The provided double value is non-finite.");
      if (s < 0 || s > e) throw new TypeError("Failed to execute 'setLiveSeekableRange' on 'MediaSource': The start provided is outside the range [0, end].");
      d.live = [s, e];
      send(d, K.live, s, e);
    }
    clearLiveSeekableRange() {
      const d = msOf(this);
      if (d.readyState !== 'open') throw domError("Failed to execute 'clearLiveSeekableRange' on 'MediaSource': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      d.live = null;
      send(d, K.live);
    }
    static isTypeSupported(type) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'isTypeSupported' on 'MediaSource': 1 argument required, but only 0 present.");
      return N.isTypeSupported(String(type));
    }
    static get canConstructInDedicatedWorker() { return false; }
  }
  handlers(MediaSource.prototype, ['sourceopen', 'sourceended', 'sourceclose']);
  tag(MediaSource, 'MediaSource');

  // https://w3c.github.io/media-source/#end-of-stream-algorithm
  const endOfStream = (ms, d, error) => {
    d.readyState = 'ended';
    if (error === undefined) {
      // The duration becomes the highest end buffered (the media process
      // does the same).
      const items = listData2.get(d.list).items;
      if (items.length) d.duration = Math.max(...items.map((sb) => sbData.get(sb).highest));
    }
    task(() => fire(ms, 'sourceended'));
    send(d, K.eos, error);
  };

  class SourceBuffer extends EventTarget {
    constructor(token, ms, id, type) {
      if (token !== TOKEN) illegal();
      super();
      sbData.set(this, {
        ms, id, type, mode: 'segments', updating: false, removed: false, ranges: [], offset: 0,
        windowStart: 0, windowEnd: Infinity, seq: 0, pending: null, bytes: 0, evictable: 0,
        quota: Infinity, highest: 0, initialized: false,
      });
    }
    get mode() { return sbOf(this).mode; }
    set mode(v) {
      const b = sbOf(this);
      const m = String(v);
      if (m !== 'segments' && m !== 'sequence') return; // WebIDL enum: invalid values are ignored
      if (b.removed) throw domError("Failed to set the 'mode' property on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to set the 'mode' property on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      reopen(b.ms, msData.get(b.ms));
      b.mode = m;
      send(msData.get(b.ms), K.mode, b.id, m);
    }
    get updating() { return sbOf(this).updating; }
    get buffered() {
      const b = sbOf(this);
      if (b.removed) throw domError("Failed to read the 'buffered' property from 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      return new TimeRanges(TOKEN, b.ranges.slice());
    }
    get timestampOffset() { return sbOf(this).offset; }
    set timestampOffset(v) {
      const b = sbOf(this);
      const x = Number(v);
      if (!Number.isFinite(x)) throw new TypeError("Failed to set the 'timestampOffset' property on 'SourceBuffer': The provided double value is non-finite.");
      if (b.removed) throw domError("Failed to set the 'timestampOffset' property on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to set the 'timestampOffset' property on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      reopen(b.ms, msData.get(b.ms));
      b.offset = x;
      send(msData.get(b.ms), K.offset, b.id, x);
    }
    get appendWindowStart() { return sbOf(this).windowStart; }
    set appendWindowStart(v) {
      const b = sbOf(this);
      const x = Number(v);
      if (!Number.isFinite(x)) throw new TypeError("Failed to set the 'appendWindowStart' property on 'SourceBuffer': The provided double value is non-finite.");
      if (b.removed) throw domError("Failed to set the 'appendWindowStart' property on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to set the 'appendWindowStart' property on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      if (x < 0 || x >= b.windowEnd) throw new TypeError(`Failed to set the 'appendWindowStart' property on 'SourceBuffer': The value provided (${x}) is outside the range [0, ${b.windowEnd}).`);
      b.windowStart = x;
      send(msData.get(b.ms), K.window, b.id, b.windowStart, b.windowEnd);
    }
    get appendWindowEnd() { return sbOf(this).windowEnd; }
    set appendWindowEnd(v) {
      const b = sbOf(this);
      const x = Number(v);
      if (Number.isNaN(x)) throw new TypeError("Failed to set the 'appendWindowEnd' property on 'SourceBuffer': The value provided is NaN.");
      if (b.removed) throw domError("Failed to set the 'appendWindowEnd' property on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to set the 'appendWindowEnd' property on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      if (x <= b.windowStart) throw new TypeError(`Failed to set the 'appendWindowEnd' property on 'SourceBuffer': The value provided (${x}) is less than or equal to the start (${b.windowStart}).`);
      b.windowEnd = x;
      send(msData.get(b.ms), K.window, b.id, b.windowStart, b.windowEnd);
    }
    get audioTracks() { return []; }
    get videoTracks() { return []; }
    get textTracks() { return []; }
    appendBuffer(data) {
      const b = sbOf(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'appendBuffer' on 'SourceBuffer': 1 argument required, but only 0 present.");
      let view;
      if (data instanceof ArrayBuffer) view = new Uint8Array(data);
      else if (ArrayBuffer.isView(data)) view = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      else {
        if (debug) N.debugLog(`appendBuffer with ${Object.prototype.toString.call(data)}`);
        throw new TypeError("Failed to execute 'appendBuffer' on 'SourceBuffer': The provided value is not of type '(ArrayBuffer or ArrayBufferView)'.");
      }
      if (debug) N.debugLog(`appendBuffer ${b.id} ${view.byteLength} bytes, updating ${b.updating}`);
      // https://w3c.github.io/media-source/#sourcebuffer-prepare-append
      if (b.removed) throw domError("Failed to execute 'appendBuffer' on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to execute 'appendBuffer' on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      const d = msData.get(b.ms);
      if (d.el && N.get(d.el, F.errorCode)) throw domError("Failed to execute 'appendBuffer' on 'SourceBuffer': The HTMLMediaElement.error attribute is not null.", 'InvalidStateError');
      reopen(b.ms, d);
      // The coded frame eviction runs in the media process; refuse what it
      // could not make room for.
      if (b.bytes - b.evictable + view.byteLength > b.quota) {
        throw domError("Failed to execute 'appendBuffer' on 'SourceBuffer': The SourceBuffer is full, and cannot free space to append additional buffers.", 'QuotaExceededError');
      }
      b.updating = true;
      b.seq++;
      b.pending = { kind: 'append', seq: b.seq };
      const sb = this;
      task(() => fire(sb, 'updatestart'));
      if (!send(d, K.append, b.id, b.seq, view.buffer, view.byteOffset, view.byteLength)) {
        // Not attached anymore: nothing will answer.
        b.updating = false;
        b.pending = null;
        task(() => { fire(sb, 'error'); fire(sb, 'updateend'); });
      }
    }
    abort() {
      const b = sbOf(this);
      if (b.removed) throw domError("Failed to execute 'abort' on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      const d = msData.get(b.ms);
      if (d.readyState !== 'open') throw domError("Failed to execute 'abort' on 'SourceBuffer': The MediaSource's readyState is not 'open'.", 'InvalidStateError');
      if (b.pending && b.pending.kind === 'remove') throw domError("Failed to execute 'abort' on 'SourceBuffer': Aborting asynchronous remove() operation is disallowed.", 'InvalidStateError');
      if (b.updating) {
        b.updating = false;
        b.pending = null;
        const sb = this;
        task(() => { fire(sb, 'abort'); fire(sb, 'updateend'); });
      }
      send(d, K.abort, b.id);
      b.windowStart = 0;
      b.windowEnd = Infinity;
      send(d, K.window, b.id, 0, Infinity);
    }
    remove(start, end) {
      const b = sbOf(this);
      if (arguments.length < 2) throw new TypeError(`Failed to execute 'remove' on 'SourceBuffer': 2 arguments required, but only ${arguments.length} present.`);
      const s = Number(start);
      const e = Number(end);
      if (!Number.isFinite(s)) throw new TypeError("Failed to execute 'remove' on 'SourceBuffer': The provided double value is non-finite.");
      if (b.removed) throw domError("Failed to execute 'remove' on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to execute 'remove' on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      const d = msData.get(b.ms);
      if (Number.isNaN(d.duration)) throw new TypeError("Failed to execute 'remove' on 'SourceBuffer': The MediaSource's duration is NaN.");
      if (s < 0 || s > d.duration) throw new TypeError(`Failed to execute 'remove' on 'SourceBuffer': The start provided (${s}) is outside the range (0, ${d.duration}).`);
      if (Number.isNaN(e) || e <= s) throw new TypeError(`Failed to execute 'remove' on 'SourceBuffer': The end value provided (${e}) must be greater than the start value provided (${s}).`);
      reopen(b.ms, d);
      b.updating = true;
      b.seq++;
      b.pending = { kind: 'remove', seq: b.seq };
      const sb = this;
      task(() => fire(sb, 'updatestart'));
      if (!send(d, K.remove, b.id, b.seq, s, e)) {
        b.updating = false;
        b.pending = null;
        task(() => { fire(sb, 'update'); fire(sb, 'updateend'); });
      }
    }
    changeType(type) {
      const b = sbOf(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'changeType' on 'SourceBuffer': 1 argument required, but only 0 present.");
      const t = String(type);
      if (t === '') throw new TypeError("Failed to execute 'changeType' on 'SourceBuffer': The type provided is empty.");
      if (b.removed) throw domError("Failed to execute 'changeType' on 'SourceBuffer': This SourceBuffer has been removed from the parent media source.", 'InvalidStateError');
      if (b.updating) throw domError("Failed to execute 'changeType' on 'SourceBuffer': This SourceBuffer is still processing an 'appendBuffer' or 'remove' operation.", 'InvalidStateError');
      if (!N.isTypeSupported(t)) throw domError(`Failed to execute 'changeType' on 'SourceBuffer': Changing to the type provided ('${t}') is not supported.`, 'NotSupportedError');
      const d = msData.get(b.ms);
      reopen(b.ms, d);
      b.type = t;
      send(d, K.changeType, b.id, t);
    }
  }
  handlers(SourceBuffer.prototype, ['updatestart', 'update', 'updateend', 'error', 'abort']);
  tag(SourceBuffer, 'SourceBuffer');

  // The hook media.rs calls: 'attach' (a load of `el` uses the media
  // source; returns whether it could), 'detach', 'report'.
  const hook = (kind, ms, a, b, c, dur, buffers) => {
    if (debug) N.debugLog(`hook ${kind} (known media source: ${msData.has(ms)})`);
    try {
      return mseHook(kind, ms, a, b, c, dur, buffers);
    } catch (e) {
      if (debug) N.debugLog(`hook ${kind} threw ${e && e.stack ? e.stack : e}`);
      throw e;
    }
  };
  function mseHook(kind, ms, a, b, c, dur, buffers) {
    const d = msData.get(ms);
    if (!d) return false;
    if (kind === 'attach') {
      if (d.readyState !== 'closed') return false;
      d.el = a;
      d.readyState = 'open';
      d.durSeq = 0;
      d.durAck = 0;
      task(() => fire(ms, 'sourceopen'));
      return true;
    }
    if (kind === 'detach') {
      // https://w3c.github.io/media-source/#mediasource-detach
      d.readyState = 'closed';
      d.duration = NaN;
      d.el = null;
      const act = listData2.get(d.active).items;
      const all = listData2.get(d.list).items;
      for (const sb of all) {
        const s = sbData.get(sb);
        s.removed = true;
        s.updating = false;
        s.pending = null;
      }
      listSet(d.active, []);
      listSet(d.list, []);
      for (let i = 0; i < act.length; i++) fire(d.active, 'removesourcebuffer');
      for (let i = 0; i < all.length; i++) fire(d.list, 'removesourcebuffer');
      fire(ms, 'sourceclose');
      return true;
    }
    if (kind !== 'report') return false;
    // (doneId, doneSeq, error, duration, buffers)
    const doneId = a;
    const doneSeq = b;
    const error = c;
    if (doneId === 0xFFFFFFFF && doneSeq !== null) d.durAck = Math.max(d.durAck, doneSeq);
    if (d.durAck >= d.durSeq && !Number.isNaN(dur) && d.readyState !== 'closed') d.duration = dur;
    const items = listData2.get(d.list).items;
    let finished = null;
    for (const r of buffers) {
      const sb = items.find((x) => sbData.get(x).id === r[0]);
      if (!sb) continue;
      const s = sbData.get(sb);
      s.bytes = r[2];
      s.evictable = r[3];
      s.quota = r[4];
      s.initialized = r[5];
      s.highest = r[6];
      s.ranges = r.slice(7);
      if (doneId === s.id && s.pending && s.pending.seq === doneSeq) {
        // Sequence mode moves timestampOffset as frames are appended.
        if (s.pending.kind === 'append' && s.mode === 'sequence') s.offset = r[1];
        finished = [sb, s];
      }
    }
    if (debug) N.debugLog(`report ${doneId}/${doneSeq} finished ${!!finished} error ${error}`);
    if (finished) {
      const [sb, s] = finished;
      const append = s.pending.kind === 'append';
      s.updating = false;
      s.pending = null;
      if (append && error !== null) {
        // https://w3c.github.io/media-source/#sourcebuffer-append-error
        fire(sb, 'error');
        fire(sb, 'updateend');
        if (d.readyState === 'open') endOfStream(ms, d, 'decode');
      } else {
        fire(sb, 'update');
        fire(sb, 'updateend');
      }
    }
    return true;
  }

  // RUSTOMIUM_MEDIA_LOG: which media API members the page uses.
  if (debug) {
    const seen = new Map();
    const trace = (proto, label, limit) => {
      for (const name of Object.getOwnPropertyNames(proto)) {
        const d = Object.getOwnPropertyDescriptor(proto, name);
        if (!d || !d.configurable || name === 'constructor') continue;
        const note = (what) => {
          const k = label + '.' + name + what;
          const n = (seen.get(k) || 0) + 1;
          seen.set(k, n);
          if (n <= limit) N.debugLog(k);
        };
        if (typeof d.value === 'function') {
          const f = d.value;
          d.value = function (...args) { note('()'); return f.apply(this, args); };
        } else if (d.get) {
          const g = d.get;
          const st = d.set;
          d.get = function () { note(''); return g.call(this); };
          if (st) d.set = function (v) { note(' = ' + String(v).slice(0, 60)); return st.call(this, v); };
        } else continue;
        Object.defineProperty(proto, name, d);
      }
    };
    trace(MediaSource.prototype, 'MediaSource', 20);
    trace(SourceBuffer.prototype, 'SourceBuffer', 20);
    trace(SourceBufferList.prototype, 'SourceBufferList', 5);
    trace(P, 'HTMLMediaElement', 20);
    if (G.HTMLVideoElement) trace(G.HTMLVideoElement.prototype, 'HTMLVideoElement', 20);
    trace(TimeRanges.prototype, 'TimeRanges', 5);
  }

  global('MediaSource', MediaSource);
  global('SourceBuffer', SourceBuffer);
  global('SourceBufferList', SourceBufferList);

  // URL.createObjectURL(mediaSource): a blob: URL naming the media source
  // for a media element's load.
  if (G.URL) {
    const create = G.URL.createObjectURL;
    const revoke = G.URL.revokeObjectURL;
    let seqUrl = 0;
    const origin = () => {
      try { return G.location.origin; } catch (e) { return 'null'; }
    };
    const uuid = () => {
      const hex = '0123456789abcdef';
      let s = '';
      for (let i = 0; i < 32; i++) s += hex[Math.floor(Math.random() * 16)];
      return `${s.slice(0, 8)}-${s.slice(8, 12)}-4${s.slice(13, 16)}-a${s.slice(17, 20)}-${s.slice(20, 32)}`;
    };
    const newUrl = (ms) => {
      seqUrl++;
      const url = `blob:${origin()}/${uuid()}`;
      N.mseRegister(url, ms, hook);
      return url;
    };
    Object.defineProperty(G.URL, 'createObjectURL', {
      value: function createObjectURL(obj) {
        if (isMs(obj)) return newUrl(obj);
        if (typeof create === 'function') return create.call(this, obj);
        throw new TypeError("Failed to execute 'createObjectURL' on 'URL': Overload resolution failed.");
      },
      writable: true, configurable: true,
    });
    Object.defineProperty(G.URL, 'revokeObjectURL', {
      value: function revokeObjectURL(url) {
        const u = String(url);
        // A load started by setting `src` before the revocation still
        // finds the media source (its resource selection runs as a later
        // task), as in other engines.
        if (u.startsWith('blob:')) later(() => N.mseRegister(u), 0);
        if (typeof revoke === 'function') return revoke.call(this, url);
        return undefined;
      },
      writable: true, configurable: true,
    });
    // srcObject = mediaSource: loads it like a src (the URL is internal).
    // srcObject = mediaStream (WebRTC's remote tracks, webrtc.js): plays
    // live; the element follows the stream's track changes.
    const srcObjects = new WeakMap();
    const release = (o) => {
      if (!o) return;
      if (o.url) N.mseRegister(o.url);
      if (o.unwatch) o.unwatch();
    };
    getter(P, 'srcObject', function () {
      brand(this);
      const o = srcObjects.get(this);
      return o ? o.obj : null;
    }, function (v) {
      const el = brand(this);
      if (v === null || v === undefined) {
        release(srcObjects.get(el));
        srcObjects.delete(el);
        N.setSrcObject(el, null);
        return;
      }
      const rtc = N.rtcShared();
      if (rtc && rtc.isStream && rtc.isStream(v)) {
        release(srcObjects.get(el));
        const o = { obj: v, url: null, unwatch: null };
        o.unwatch = rtc.watch(v, () => {
          if (srcObjects.get(el) === o) N.streamTracks(el, JSON.stringify(rtc.describe(v)));
        });
        srcObjects.set(el, o);
        N.setSrcStream(el, JSON.stringify(rtc.describe(v)));
        return;
      }
      if (!isMs(v)) throw new TypeError("Failed to set the 'srcObject' property on 'HTMLMediaElement': The provided value is not of type '(MediaSourceHandle or MediaStream)'.");
      release(srcObjects.get(el));
      const url = newUrl(v);
      srcObjects.set(el, { obj: v, url, unwatch: null });
      N.setSrcObject(el, url);
    });
  }

  // ------------------------------------------------------------ Media Capabilities
  // https://w3c.github.io/media-capabilities/ — decodingInfo() answers from
  // what this build decodes and what software decoding keeps up with;
  // encodingInfo() supports nothing (no encoders).
  if (G.Navigator && !('mediaCapabilities' in G.Navigator.prototype)) {
    const validMime = (t, kind) => {
      if (typeof t !== 'string' || !/^[a-z]+\/[a-z0-9.+-]+(\s*;.*)?$/i.test(t.trim())) return false;
      return t.trim().toLowerCase().startsWith(kind + '/');
    };
    const checkConfig = (config, name, encoding) => {
      const fail = (m) => { throw new TypeError(`Failed to execute '${name}' on 'MediaCapabilities': ${m}`); };
      if (config === null || typeof config !== 'object') fail("parameter 1 is not of type 'MediaConfiguration'.");
      const types = encoding ? ['record', 'webrtc'] : ['file', 'media-source', 'webrtc'];
      if (config.type === undefined) fail("required member type is undefined.");
      if (!types.includes(String(config.type))) fail(`The provided value '${config.type}' is not a valid enum value of type ${encoding ? 'MediaEncodingType' : 'MediaDecodingType'}.`);
      if (!config.video && !config.audio) fail("The configuration dictionary has neither |video| nor |audio| specified.");
      if (config.video) {
        const v = config.video;
        for (const k of ['contentType', 'width', 'height', 'bitrate', 'framerate']) {
          if (v[k] === undefined) fail(`required member ${k} is undefined.`);
        }
        if (!validMime(String(v.contentType), 'video')) fail(`The provided contentType '${v.contentType}' is not a valid video MIME type.`);
        if (!(Number(v.framerate) > 0) || !Number.isFinite(Number(v.framerate))) fail('The provided framerate is not a positive finite number.');
      }
      if (config.audio) {
        if (config.audio.contentType === undefined) fail('required member contentType is undefined.');
        if (!validMime(String(config.audio.contentType), 'audio')) fail(`The provided contentType '${config.audio.contentType}' is not a valid audio MIME type.`);
      }
    };
    const supportedType = (type, t) => (type === 'media-source' ? N.isTypeSupported(t) : N.canPlayType(t) !== '');
    class MediaCapabilities {
      constructor(token) { if (token !== TOKEN) illegal(); }
      decodingInfo(config) {
        try {
          if (arguments.length < 1) throw new TypeError("Failed to execute 'decodingInfo' on 'MediaCapabilities': 1 argument required, but only 0 present.");
          checkConfig(config, 'decodingInfo', false);
        } catch (e) { return Promise.reject(e); }
        const type = String(config.type);
        let supported = true;
        let smooth = true;
        let efficient = true;
        if (config.video) {
          const v = config.video;
          const t = String(v.contentType);
          const [ok, fast] = N.videoDecoding(t, Number(v.width), Number(v.height), Number(v.framerate));
          const playable = ok && (type === 'media-source' || N.canPlayType(t) !== '');
          supported = supported && playable;
          smooth = smooth && playable && fast;
          // Software decoding.
          efficient = false;
        }
        if (config.audio) {
          const ok = supportedType(type, String(config.audio.contentType));
          supported = supported && ok;
          smooth = smooth && ok;
          efficient = efficient && ok;
        }
        if (type === 'webrtc') supported = false;
        if (!supported) { smooth = false; efficient = false; }
        return Promise.resolve({ supported, smooth, powerEfficient: efficient, configuration: config });
      }
      encodingInfo(config) {
        try {
          if (arguments.length < 1) throw new TypeError("Failed to execute 'encodingInfo' on 'MediaCapabilities': 1 argument required, but only 0 present.");
          checkConfig(config, 'encodingInfo', true);
        } catch (e) { return Promise.reject(e); }
        // Recording: what MediaRecorder takes (capture.js).
        let supported = false;
        if (config.type === 'record' && typeof G.MediaRecorder === 'function') {
          const types = [config.video, config.audio].filter(Boolean).map((c) => c.contentType);
          supported = types.length > 0 && types.every((t) => G.MediaRecorder.isTypeSupported(t));
        }
        return Promise.resolve({ supported, smooth: supported, powerEfficient: false, configuration: config });
      }
    }
    tag(MediaCapabilities, 'MediaCapabilities');
    global('MediaCapabilities', MediaCapabilities);
    const caps = new MediaCapabilities(TOKEN);
    getter(G.Navigator.prototype, 'mediaCapabilities', function () { return caps; });
  }
  // https://w3c.github.io/mediacapture-output/#htmlmediaelement-extensions
  // ([SecureContext]: removed from insecure windows, see crypto.rs). Every
  // listed output is the system's default device, so a valid sinkId
  // changes nothing about where the element plays.
  {
    const P = G.HTMLMediaElement.prototype;
    const sinks = new WeakMap();
    getter(P, 'sinkId', function () { return sinks.get(brand(this)) || ''; });
    method(P, 'setSinkId', function setSinkId(sinkId) {
      let el;
      try { el = brand(this); } catch (e) { return Promise.reject(e); }
      if (arguments.length < 1) return Promise.reject(new TypeError("Failed to execute 'setSinkId' on 'HTMLMediaElement': 1 argument required, but only 0 present."));
      const id = String(sinkId);
      return new Promise((resolve, reject) => {
        const done = () => { sinks.set(el, id); resolve(); };
        if (id === '' || id === (sinks.get(el) || '')) { setTimeout(done, 0); return; }
        const md = G.navigator && G.navigator.mediaDevices;
        if (!md) { reject(new DOMException('Requested device not found', 'NotFoundError')); return; }
        md.enumerateDevices().then((list) => {
          if (list.some((d) => d.kind === 'audiooutput' && d.deviceId === id)) done();
          else reject(new DOMException('Requested device not found', 'NotFoundError'));
        }, reject);
      });
    });
  }
  // https://html.spec.whatwg.org/multipage/interaction.html#the-useractivation-interface
  if (G.Navigator && !('userActivation' in G.Navigator.prototype)) {
    class UserActivation {
      constructor(token) { if (token !== TOKEN) illegal(); }
      get isActive() { return N.activation()[0]; }
      get hasBeenActive() { return N.activation()[1]; }
    }
    tag(UserActivation, 'UserActivation');
    global('UserActivation', UserActivation);
    const ua = new UserActivation(TOKEN);
    getter(G.Navigator.prototype, 'userActivation', function () { return ua; });
  }
  // https://w3c.github.io/autoplay/: media may play with sound after a
  // user gesture (or for allowed sites), muted otherwise.
  if (G.Navigator && !('getAutoplayPolicy' in G.Navigator.prototype)) {
    method(G.Navigator.prototype, 'getAutoplayPolicy', function getAutoplayPolicy(what) {
      const ok = ['mediaelement', 'audiocontext'];
      const isMedia = G.HTMLMediaElement && what instanceof G.HTMLMediaElement;
      if (!isMedia && !ok.includes(what)) {
        throw new TypeError("Failed to execute 'getAutoplayPolicy' on 'Navigator': The provided value is not a valid enum value of type AutoplayPolicyMediaType.");
      }
      return N.activation()[2] ? 'allowed' : 'allowed-muted';
    });
  }
  // Picture-in-picture is not offered (the API's feature check).
  if (G.Document && !('pictureInPictureEnabled' in G.Document.prototype)) {
    getter(G.Document.prototype, 'pictureInPictureEnabled', function () { return false; });
  }
})
