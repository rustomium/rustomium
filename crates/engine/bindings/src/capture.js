// Media capture from elements and recording (see capture.rs):
// HTMLCanvasElement.captureStream(), CanvasCaptureMediaStreamTrack,
// HTMLMediaElement.captureStream(), MediaRecorder and BlobEvent. Captured
// pictures go to media-process sources the page feeds; recordings are
// encoded and written in the media process. Runs once per window realm
// (loaded on first use) and receives its natives as `N`.
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const illegal = () => new TypeError('Illegal constructor');
  const fail = (message, name) => new DOMException(message, name);
  const TOKEN = {};
  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  // (`brand` throws for a `this` that is no such object.)
  const handler = (P, type, brand) => {
    const slot = new WeakMap();
    getter(P, 'on' + type, function () { brand(this); const h = slot.get(this); return h ? h.fn : null; }, function (v) {
      brand(this);
      const old = slot.get(this);
      if (old) this.removeEventListener(type, old.listener);
      if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
        const fn = v;
        const listener = function (e) { if (typeof fn === 'function') return fn.call(this, e); };
        slot.set(this, { fn, listener });
        this.addEventListener(type, listener);
      } else {
        slot.delete(this);
      }
    });
  };
  // Streams and tracks (webrtc.js, loaded now).
  const MST = G.MediaStreamTrack, MS = G.MediaStream;
  const RTC = N.rtcShared() || N.rtcShared({});
  if (typeof MST !== 'function' || typeof RTC.pushedTrack !== 'function') return;
  const queue = (fn) => G.setTimeout(fn, 0);

  // ------------------------------------------------------------ frame pump
  // Live element captures look for new pictures at each rendering update
  // (an animation frame) while they last.
  const captures = new Set();
  let pumping = false;
  const pump = (now) => {
    pumping = false;
    for (const c of Array.from(captures)) {
      try { c.tick(now); } catch (e) { /* the capture's */ }
    }
    schedule();
  };
  const schedule = () => {
    if (pumping || !captures.size || typeof G.requestAnimationFrame !== 'function') return;
    pumping = true;
    G.requestAnimationFrame(pump);
  };

  // ------------------------------------------------------------ canvas capture
  // https://w3c.github.io/mediacapture-fromelement/#the-canvascapturemediastreamtrack
  const CAP = new WeakMap();
  const captureOf = (track) => {
    const c = CAP.get(track);
    if (!c) throw new TypeError('Illegal invocation');
    return c;
  };
  class CanvasCaptureMediaStreamTrack extends MST {
    constructor() { throw illegal(); }
    get canvas() { return captureOf(this).canvas; }
    requestFrame() {
      const c = captureOf(this);
      c.requested = true;
      schedule();
    }
  }
  tag(CanvasCaptureMediaStreamTrack, 'CanvasCaptureMediaStreamTrack');
  global('CanvasCaptureMediaStreamTrack', CanvasCaptureMediaStreamTrack);

  if (G.HTMLCanvasElement) {
    method(G.HTMLCanvasElement.prototype, 'captureStream', function captureStream(...args) {
      if (!(this instanceof G.HTMLCanvasElement)) throw new TypeError("Illegal invocation");
      // (Optional: not counted in `length`.)
      const frameRequestRate = args[0];
      let rate;
      if (frameRequestRate !== undefined) {
        rate = Number(frameRequestRate);
        if (!Number.isFinite(rate)) throw new TypeError("Failed to execute 'captureStream' on 'HTMLCanvasElement': The provided double value is non-finite.");
        if (rate < 0) throw fail("Failed to execute 'captureStream' on 'HTMLCanvasElement': Given frame rate is not supported.", 'NotSupportedError');
      }
      const canvas = this;
      const source = N.pushVideo();
      const cap = { canvas, rate, last: -1, lastTime: -Infinity, requested: false };
      const pushed = {
        source: source || null,
        end() {
          captures.delete(cap);
          if (source) N.endSource(source);
        },
        clone(t) { CAP.set(t, cap); },
      };
      const settings = () => {
        const s = { width: canvas.width, height: canvas.height };
        if (rate !== undefined) s.frameRate = rate;
        return s;
      };
      const track = RTC.pushedTrack('video', '', pushed, settings, CanvasCaptureMediaStreamTrack.prototype);
      CAP.set(track, cap);
      cap.tick = (now) => {
        if (rate === 0 && !cap.requested) return;
        if (rate > 0 && !cap.requested && now - cap.lastTime < 1000 / rate - 1) return;
        const v = N.canvasFrame(canvas, source, cap.last, cap.requested);
        if (v >= 0) {
          cap.last = v;
          cap.lastTime = now;
          cap.requested = false;
        }
      };
      captures.add(cap);
      schedule();
      return new MS([track]);
    });
  }

  // ------------------------------------------------------------ media element capture
  // https://w3c.github.io/mediacapture-fromelement/#html-media-element-media-capture-extensions
  // A video element's pictures become a video track once it has some;
  // the tracks end when the element ends or loads something else, and new
  // ones come with the next load.
  if (G.HTMLMediaElement) {
    const STREAMS = new WeakMap();
    const elementCapture = (el) => {
      const stream = new MS();
      const cap = { el, stream, video: null, source: 0, playing: false };
      const end = () => {
        const t = cap.video;
        if (!t) return;
        cap.video = null;
        stream.removeTrack(t);
        RTC.endTrack(t);
      };
      const begin = () => {
        if (cap.video || !(G.HTMLVideoElement && el instanceof G.HTMLVideoElement)) return;
        if (!(el.videoWidth > 0) || el.ended) return;
        const source = N.pushVideo();
        const pushed = { source: source || null, end() { if (source) N.endSource(source); } };
        const settings = () => ({ width: el.videoWidth, height: el.videoHeight });
        const t = RTC.pushedTrack('video', '', pushed, settings, null);
        cap.video = t;
        cap.source = source;
        stream.addTrack(t);
        fire(stream, new G.MediaStreamTrackEvent('addtrack', { track: t }));
      };
      cap.tick = () => {
        if (!cap.video || !cap.source) return;
        if (el.paused && cap.sent) return;
        cap.sent = N.elementFrame(el, cap.source) || cap.sent;
      };
      for (const type of ['loadedmetadata', 'loadeddata', 'playing', 'resize']) el.addEventListener(type, () => { begin(); cap.sent = false; schedule(); });
      for (const type of ['ended', 'emptied', 'abort']) el.addEventListener(type, end);
      el.addEventListener('seeked', () => { cap.sent = false; });
      captures.add(cap);
      begin();
      schedule();
      return stream;
    };
    method(G.HTMLMediaElement.prototype, 'captureStream', function captureStream() {
      if (!(this instanceof G.HTMLMediaElement)) throw new TypeError('Illegal invocation');
      const s = elementCapture(this);
      let list = STREAMS.get(this);
      if (!list) STREAMS.set(this, list = []);
      list.push(s);
      return s;
    });
  }

  // ------------------------------------------------------------ BlobEvent
  // https://w3c.github.io/mediacapture-record/#blobevent-section
  const BE = new WeakMap();
  class BlobEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError(`Failed to construct 'BlobEvent': 2 arguments required, but only ${arguments.length} present.`);
      if (init === null || typeof init !== 'object') throw new TypeError("Failed to construct 'BlobEvent': The provided value is not of type 'BlobEventInit'.");
      const data = init.data;
      if (!(data instanceof G.Blob)) throw new TypeError("Failed to construct 'BlobEvent': Failed to read the 'data' property from 'BlobEventInit': Required member is undefined.");
      const timecode = init.timecode === undefined ? NaN : Number(init.timecode);
      super(type, init);
      BE.set(this, { data, timecode });
    }
    get data() { return BE.get(this).data; }
    get timecode() { return BE.get(this).timecode; }
  }
  tag(BlobEvent, 'BlobEvent');
  global('BlobEvent', BlobEvent);

  // ------------------------------------------------------------ MediaRecorder
  // https://w3c.github.io/mediacapture-record/#mediarecorder-api
  const CONTAINERS = { webm: false, 'x-matroska': true, matroska: true };
  const VIDEO_CODECS = ['vp8', 'vp9'];
  const AUDIO_CODECS = ['opus', 'pcm'];
  // Codecs recorders knew of before support was detected when recording
  // starts: a type naming one of them that is not supported is refused at
  // once; other codecs fail asynchronously (an error event after start()).
  // https://github.com/w3c/mediacapture-record/pull/226
  const KNOWN_CODECS = ['vp8', 'vp9', 'vp09', 'av1', 'av01', 'avc1', 'avc3', 'h264', 'hvc1', 'hev1', 'h265',
    'opus', 'vorbis', 'pcm', 'mp4a', 'aac', 'mp3', 'flac'];
  // `type/subtype; codecs="a, b"` → { type, sub, codecs } or null.
  const parseMime = (t) => {
    const m = /^\s*([a-z]+)\/([a-z0-9.+-]+)\s*((?:;.*)?)$/i.exec(String(t));
    if (!m) return null;
    let codecs = null;
    for (const p of m[3].split(';').slice(1)) {
      const i = p.indexOf('=');
      if (i < 0) continue;
      if (p.slice(0, i).trim().toLowerCase() !== 'codecs') continue;
      const v = p.slice(i + 1).trim().replace(/^"(.*)"$/, '$1').replace(/^'(.*)'$/, '$1');
      codecs = v.split(',').map((c) => c.trim().toLowerCase()).filter(Boolean);
    }
    return { type: m[1].toLowerCase(), sub: m[2].toLowerCase(), codecs };
  };
  // A type the constructor takes: a known container whose codecs it may
  // not know (those are refused when recording starts).
  const plausible = (t) => {
    const p = parseMime(t);
    if (!p || (p.type !== 'audio' && p.type !== 'video') || !(p.sub in CONTAINERS)) return false;
    const old = (p.codecs || []).filter((c) => KNOWN_CODECS.includes(c.split('.')[0]));
    // Only the known codecs decide (a type of those alone).
    if (!old.length) return true;
    return supported(`${p.type}/${p.sub};codecs="${old.join(',')}"`);
  };
  // The container and codecs of a supported type, or null.
  const resolve = (t) => {
    const p = parseMime(t);
    if (!p || (p.type !== 'audio' && p.type !== 'video')) return null;
    if (!(p.sub in CONTAINERS)) return null;
    let video = null, audio = null;
    for (const c of p.codecs || []) {
      const base = c.split('.')[0];
      if (VIDEO_CODECS.includes(base) && p.type === 'video' && !video) video = base;
      else if (AUDIO_CODECS.includes(base) && !audio) audio = base;
      else return null;
      if (!N.canEncode(base)) return null;
    }
    return { type: p.type, sub: p.sub, matroska: CONTAINERS[p.sub], codecs: p.codecs, video, audio };
  };
  const supported = (t) => resolve(t) !== null;

  const MR = new WeakMap();
  const recorders = new Map();
  N.jobHook((job, kind, a, b, c) => {
    const rec = recorders.get(job);
    if (rec) rec(kind, a, b, c);
  });
  const fire = (target, e) => N.dispatch(target, N.trusted(e) || e);
  const DEFAULT_VIDEO_BPS = 2500000;
  const DEFAULT_AUDIO_BPS = 128000;

  const recorder = (o) => {
    if (!MR.has(o)) throw new TypeError('Illegal invocation');
  };
  class MediaRecorder extends EventTarget {
    constructor(stream, options = undefined) {
      const where = "Failed to construct 'MediaRecorder'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      if (!N.fullyActive()) throw fail(`${where}: Execution context is detached.`, 'NotSupportedError');
      if (!(stream instanceof MS)) throw new TypeError(`${where}: parameter 1 is not of type 'MediaStream'.`);
      if (options !== undefined && options !== null && typeof options !== 'object') throw new TypeError(`${where}: The provided value is not of type 'MediaRecorderOptions'.`);
      const o = options || {};
      // Dictionary members in lexicographic order.
      const audioBps = o.audioBitsPerSecond === undefined ? undefined : Number(o.audioBitsPerSecond) >>> 0;
      const bps = o.bitsPerSecond === undefined ? undefined : Number(o.bitsPerSecond) >>> 0;
      const mimeType = o.mimeType === undefined ? '' : String(o.mimeType);
      const videoBps = o.videoBitsPerSecond === undefined ? undefined : Number(o.videoBitsPerSecond) >>> 0;
      const keyCount = o.videoKeyFrameIntervalCount === undefined ? undefined : Number(o.videoKeyFrameIntervalCount) >>> 0;
      const keyMs = o.videoKeyFrameIntervalDuration === undefined ? undefined : Number(o.videoKeyFrameIntervalDuration);
      if (keyCount !== undefined && keyMs !== undefined) throw fail(`${where}: Both videoKeyFrameIntervalDuration and videoKeyFrameIntervalCount can't be specified.`, 'NotSupportedError');
      if (mimeType !== '' && !plausible(mimeType)) throw fail(`${where}: Unsupported mimeType: ${mimeType}`, 'NotSupportedError');
      super();
      let audio = audioBps === undefined ? DEFAULT_AUDIO_BPS : audioBps;
      let video = videoBps === undefined ? DEFAULT_VIDEO_BPS : videoBps;
      if (bps !== undefined) {
        audio = Math.min(Math.max(Math.round(bps * 0.1), 5000), DEFAULT_AUDIO_BPS);
        video = Math.max(bps - audio, 1);
      }
      MR.set(this, {
        stream, mimeType, state: 'inactive', audioBps: audio, videoBps: video, bps,
        keyCount: keyCount || 0, keyMs: Number.isFinite(keyMs) ? Math.max(0, keyMs) : 0,
        job: 0, started: false, tracks: null, unwatch: null,
      });
    }
    get stream() { return MR.get(this).stream; }
    get mimeType() { return MR.get(this).mimeType; }
    get state() { return MR.get(this).state; }
    get videoBitsPerSecond() { return MR.get(this).videoBps; }
    get audioBitsPerSecond() { return MR.get(this).audioBps; }
    get audioBitrateMode() { recorder(this); return 'variable'; }

    start(timeslice = undefined) {
      recorder(this);
      const where = "Failed to execute 'start' on 'MediaRecorder'";
      const s = MR.get(this);
      const slice = timeslice === undefined ? undefined : Number(timeslice) >>> 0;
      if (s.state !== 'inactive') throw fail(`${where}: The MediaRecorder's state is '${s.state}'.`, 'InvalidStateError');
      if (!N.fullyActive()) throw fail(`${where}: Execution context is detached.`, 'NotSupportedError');
      const live = s.stream.getTracks().filter((t) => t.readyState === 'live');
      if (!live.length) throw fail(`${where}: The MediaRecorder cannot start because there are no audio or video tracks available.`, 'NotSupportedError');
      const vt = live.find((t) => t.kind === 'video') || null;
      const at = live.find((t) => t.kind === 'audio') || null;
      const r = s.mimeType ? resolve(s.mimeType) : null;
      if (r && vt && r.type === 'audio') throw fail(`${where}: There was an error starting the MediaRecorder.`, 'NotSupportedError');
      // A total bitrate goes to the tracks there are.
      if (s.bps !== undefined && !(vt && at)) {
        if (vt) { s.videoBps = s.bps; s.audioBps = 0; } else { s.audioBps = s.bps; s.videoBps = 0; }
      }
      if (s.mimeType && !r) {
        // A codec it does not know: an error once recording "started".
        s.state = 'recording';
        s.job = 0;
        queue(() => {
          if (s.state === 'inactive' || s.job) return;
          s.state = 'inactive';
          fire(this, new G.ErrorEvent('error', { error: fail(`Unsupported mimeType: ${s.mimeType}`, 'NotSupportedError') }));
        });
        return;
      }
      if (r && r.codecs && ((vt && !r.video) || (at && !r.audio && r.video === null))) throw fail(`${where}: There was an error starting the MediaRecorder.`, 'NotSupportedError');
      const vcodec = (r && r.video) || 'vp8';
      const acodec = (r && r.audio) || 'opus';
      const matroska = r ? r.matroska : false;
      if (vt && !N.canEncode(vcodec)) throw fail(`${where}: There was an error starting the MediaRecorder.`, 'NotSupportedError');
      if (at && !N.canEncode(acodec)) throw fail(`${where}: There was an error starting the MediaRecorder.`, 'NotSupportedError');
      const config = { matroska };
      if (slice !== undefined) config.timeslice = slice;
      if (vt) {
        const st = vt.getSettings();
        config.video = {
          source: RTC.trackSource(vt) || 0, codec: vcodec, bitrate: s.videoBps,
          width: (st && st.width) | 0, height: (st && st.height) | 0,
          keyMs: s.keyMs, keyFrames: s.keyCount,
        };
      }
      if (at) config.audio = { source: RTC.trackSource(at) || 0, codec: acodec, bitrate: s.audioBps };
      const container = (vt ? 'video/' : 'audio/') + (matroska ? 'x-matroska' : 'webm');
      const codecs = [vt ? vcodec : null, at ? acodec : null].filter(Boolean).join(',');
      s.resolved = `${container};codecs=${codecs}`;
      s.state = 'recording';
      s.started = false;
      s.tracks = live;
      const job = N.recordStart(JSON.stringify(config));
      s.job = job;
      const rec = this;
      const finish = () => {
        if (s.unwatch) { s.unwatch(); s.unwatch = null; }
        for (const fn of s.trackWatches || []) fn.off = true;
        recorders.delete(job);
        N.jobClose(job);
      };
      const startEvent = () => {
        if (s.started) return;
        s.started = true;
        if (!s.mimeType) s.mimeType = s.resolved;
        fire(rec, new Event('start'));
      };
      // The data of the recording so far, as a Blob event; timecodes count
      // from the first data's.
      let base = null;
      const data = (buffer, timecode) => {
        if (base === null && buffer && buffer.byteLength) base = timecode;
        const blob = new G.Blob(buffer ? [buffer] : [], { type: s.mimeType || s.resolved });
        fire(rec, new BlobEvent('dataavailable', { data: blob, timecode: base === null ? 0 : Math.max(0, timecode - base) }));
      };
      if (job) {
        recorders.set(job, (kind, a, b, c) => {
          if (s.job !== job) return;
          if (kind === 'started') {
            if (s.state !== 'inactive' || !s.started) startEvent();
          } else if (kind === 'data') {
            startEvent();
            data(a, b);
            if (c) {
              s.job = 0;
              finish();
              s.state = 'inactive';
              // Not once its document went away (in a dataavailable
              // handler, say).
              if (N.fullyActive()) fire(rec, new Event('stop'));
            }
          } else if (kind === 'error') {
            stopWithError(fail(b, a));
          }
        });
      }
      // An error: the recording stops (spec: "stop recording with an
      // error"): error, the data, stop.
      const stopWithError = (error) => {
        if (s.state === 'inactive' && !s.job) return;
        s.state = 'inactive';
        const ev = new G.ErrorEvent('error', { error, message: error.message });
        fire(rec, ev);
        if (s.job) N.recordCmd(s.job, 'stop');
        else { finish(); fire(rec, new Event('stop')); }
      };
      s.stopWithError = stopWithError;
      // The track set must not change; the recording ends with the last
      // live track.
      const original = s.stream.getTracks();
      s.unwatch = RTC.watch(s.stream, () => {
        if (s.state === 'inactive') return;
        const now = s.stream.getTracks();
        if (now.length !== original.length || now.some((t) => !original.includes(t))) {
          queue(() => {
            // (Stopped meanwhile: no error.)
            if (s.state === 'inactive' || s.job !== job) return;
            startEvent();
            if (s.state === 'inactive') return;
            stopWithError(fail('An attempt was made to modify the stream\'s track set.', 'InvalidModificationError'));
          });
          return;
        }
        if (!now.some((t) => t.readyState === 'live')) queue(() => rec.stop());
      });
      // Disabled tracks record black pictures and silence.
      const enabled = () => {
        if (s.job) N.recordEnabled(s.job, vt ? vt.enabled : true, at ? at.enabled : true);
      };
      s.trackWatches = [];
      for (const t of [vt, at].filter(Boolean)) {
        const w = (change) => {
          if (w.off) return;
          if (change === 'enabled') enabled();
        };
        s.trackWatches.push(w);
        RTC.watchTrack(t, w);
      }
      if ((vt && !vt.enabled) || (at && !at.enabled)) enabled();
      if (!job) {
        // No media process: the recording fails at once.
        queue(() => stopWithError(fail('The recording could not be started.', 'UnknownError')));
      }
    }

    stop() {
      const s = MR.get(this);
      if (s.state === 'inactive') return;
      s.state = 'inactive';
      if (s.job) N.recordCmd(s.job, 'stop');
    }

    pause() {
      const s = MR.get(this);
      if (s.state === 'inactive') throw fail("Failed to execute 'pause' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.", 'InvalidStateError');
      if (s.state === 'paused') return;
      s.state = 'paused';
      if (s.job) N.recordCmd(s.job, 'pause');
      queue(() => fire(this, new Event('pause')));
    }

    resume() {
      const s = MR.get(this);
      if (s.state === 'inactive') throw fail("Failed to execute 'resume' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.", 'InvalidStateError');
      if (s.state === 'recording') return;
      s.state = 'recording';
      if (s.job) N.recordCmd(s.job, 'resume');
      queue(() => fire(this, new Event('resume')));
    }

    requestData() {
      const s = MR.get(this);
      if (s.state === 'inactive') throw fail("Failed to execute 'requestData' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.", 'InvalidStateError');
      if (s.job) N.recordCmd(s.job, 'requestData');
    }

    static isTypeSupported(type) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'isTypeSupported' on 'MediaRecorder': 1 argument required, but only 0 present.");
      const t = String(type);
      return t === '' || supported(t);
    }
  }
  for (const e of ['start', 'stop', 'dataavailable', 'pause', 'resume', 'error']) handler(MediaRecorder.prototype, e, recorder);
  Object.defineProperty(MediaRecorder, 'isTypeSupported', { enumerable: true });
  tag(MediaRecorder, 'MediaRecorder');
  global('MediaRecorder', MediaRecorder);
  // encodingInfo({type: 'record'}) (media.js) asks the recorder.
  RTC.recordSupported = (t) => supported(String(t));
})
