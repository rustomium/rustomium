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
  // No MediaStream / MediaSource yet.
  getter(P, 'srcObject', function () { brand(this); return null; }, function (v) {
    if (v !== null && v !== undefined) throw new TypeError("Failed to set the 'srcObject' property on 'HTMLMediaElement': The provided value is not of type 'MediaProvider'.");
  });

  // https://html.spec.whatwg.org/multipage/media.html#dom-video-videowidth
  if (G.HTMLVideoElement) {
    const V = G.HTMLVideoElement.prototype;
    getter(V, 'videoWidth', function () { return 0; });
    getter(V, 'videoHeight', function () { return 0; });
  }
})
