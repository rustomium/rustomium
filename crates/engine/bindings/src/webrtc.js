// WebRTC (see webrtc.rs): RTCPeerConnection, RTCDataChannel and friends in
// window realms. Signalling (SDP, JSEP) is native (`N.offer`, `N.setLocal`,
// ...); the transport runs in the network service and reports through
// `N.hook` as tasks. Shapes, defaults and messages follow Chrome 158.
//
// Spec: https://w3c.github.io/webrtc-pc/
(function (N) {
  'use strict';
  const G = globalThis;
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fire = (target, ev) => N.dispatch(target, N.trusted(ev) || ev);
  const fail = (msg, name) => new DOMException(msg, name);
  const hidden = (o, k, v) => Object.defineProperty(o, k, { value: v, writable: true, configurable: true });
  const queueTask = (fn) => setTimeout(fn, 0);
  const PC = "on 'RTCPeerConnection'";
  const exec = (op, msg) => `Failed to execute '${op}' ${PC}: ${msg}`;
  const mkErr = (op, e) => {
    if (!e) return fail(exec(op, 'Unknown error'), 'OperationError');
    if (e.name === 'TypeError') return new TypeError(exec(op, e.message));
    return fail(exec(op, e.message), e.name);
  };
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
  const uuid = () => {
    const b = new Uint8Array(16);
    crypto.getRandomValues(b);
    b[6] = (b[6] & 0x0f) | 0x40; b[8] = (b[8] & 0x3f) | 0x80;
    const h = Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
    return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
  };

  // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes
  function handler(P, name) {
    const slot = new WeakMap();
    Object.defineProperty(P, 'on' + name, {
      configurable: true, enumerable: true,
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
  const illegal = () => new TypeError('Illegal constructor');
  const TOKEN = {};

  // ------------------------------------------------------- media streams

  // Stream tables shared with media.js (`srcObject = stream`): a remote
  // track's source is its receiver's (peer connection, mid); media
  // elements watch the streams they play.
  const RTC = N.rtcShared() || N.rtcShared({});
  // track → state; stream → state (both set below).
  const TS = new WeakMap();
  const MS = new WeakMap();
  const notifyStream = (stream) => {
    const st = MS.get(stream);
    if (st) for (const fn of Array.from(st.watchers)) { try { fn(); } catch (e) { /* the element's */ } }
  };
  const notifyTrack = (track) => {
    const st = TS.get(track);
    if (st) for (const s of Array.from(st.streams)) notifyStream(s);
  };
  let MediaStreamTrack = G.MediaStreamTrack;
  if (typeof MediaStreamTrack !== 'function') {
    MediaStreamTrack = class MediaStreamTrack extends EventTarget {
      constructor(token, kind, label, src) {
        if (token !== TOKEN) throw illegal();
        super();
        TS.set(this, { kind, label, id: uuid(), enabled: true, muted: true, state: 'live', hint: '', src: src || null, streams: new Set() });
      }
      get kind() { return TS.get(this).kind; }
      get id() { return TS.get(this).id; }
      get label() { return TS.get(this).label; }
      get enabled() { return TS.get(this).enabled; }
      set enabled(v) {
        const st = TS.get(this);
        if (st.enabled === !!v) return;
        st.enabled = !!v;
        notifyTrack(this);
        if (st.tap && st.tapWatchers) for (const fn of Array.from(st.tapWatchers)) fn('enabled', st.enabled);
        if (st.senders) for (const fn of Array.from(st.senders)) fn();
        if (st.watchers) for (const fn of Array.from(st.watchers)) fn('enabled', st.enabled);
      }
      get muted() { return TS.get(this).muted; }
      get readyState() { return TS.get(this).state; }
      get contentHint() { return TS.get(this).hint; }
      set contentHint(v) { TS.get(this).hint = String(v); }
      clone() {
        const st = TS.get(this);
        const c = new MediaStreamTrack(TOKEN, this.kind, this.label, st.src);
        const cs = TS.get(c);
        cs.enabled = st.enabled; cs.muted = st.muted; cs.state = st.state; cs.hint = st.hint;
        if (st.tap) cs.tap = st.tap;
        // A captured element's or canvas's track: the clone shares its
        // source (and class).
        if (st.pushed) {
          cs.pushed = st.pushed;
          cs.settings = st.settings;
          if (cs.state === 'live') st.pushed.refs++;
          Object.setPrototypeOf(c, Object.getPrototypeOf(this));
          if (st.pushed.clone) st.pushed.clone(c);
        }
        if (st.clones) st.clones.add(c); else st.clones = new Set([c]);
        if (st.local) {
          cs.local = Object.assign({}, st.local, { constraints: Object.assign({}, st.local.constraints) });
          const src = SOURCES.get(st.local.source);
          if (src && st.state === 'live') src.tracks.add(c);
        }
        return c;
      }
      stop() {
        const st = TS.get(this);
        if (st.state === 'ended') return;
        st.state = 'ended';
        notifyTrack(this);
        if (st.local) releaseSource(st.local.source);
        if (st.tap && st.tapWatchers) for (const fn of st.tapWatchers.splice(0)) fn('ended', false);
        if (st.pushed && --st.pushed.refs === 0) st.pushed.end();
        if (st.watchers) for (const fn of st.watchers.splice(0)) fn('ended', false);
      }
      getCapabilities() { return TS.get(this).local ? capabilitiesOf(this) : {}; }
      // Capture Handle: no captured page exposes a handle yet.
      getCaptureHandle() { return null; }
      getConstraints() { const l = TS.get(this).local; return l ? Object.assign({}, l.constraints) : {}; }
      getSettings() {
        const st = TS.get(this);
        if (st.settings) return st.settings();
        return st.local ? settingsOf(this) : {};
      }
      applyConstraints(c) {
        const st = TS.get(this);
        if (c !== undefined && c !== null && typeof c !== 'object') return Promise.reject(new TypeError("Failed to execute 'applyConstraints' on 'MediaStreamTrack': The provided value is not of type 'MediaTrackConstraints'."));
        if (!st.local || st.state === 'ended') return Promise.resolve();
        const bad = applyTo(this, c || {});
        if (bad) return Promise.reject(new OverconstrainedError(bad, 'Cannot satisfy constraints'));
        notifyTrack(this);
        return Promise.resolve();
      }
    };
    for (const e of ['mute', 'unmute', 'ended', 'capturehandlechange']) handler(MediaStreamTrack.prototype, e);
    // Web Audio (webaudio.js): a MediaStreamAudioDestinationNode's track
    // (its audio reaches MediaStreamAudioSourceNodes through `tap`).
    hidden(MediaStreamTrack, '__tapTrack', (tap) => {
      const t = new MediaStreamTrack(TOKEN, 'audio', 'MediaStreamAudioDestinationNode', null);
      const st = TS.get(t);
      st.tap = tap;
      st.muted = false;
      return t;
    });
    hidden(MediaStreamTrack, '__tapOf', (t) => {
      const st = TS.get(t);
      return st && st.state === 'live' ? st.tap || null : null;
    });
    // `fn(change, enabled)` runs when track `t` is enabled or disabled
    // ('enabled') and once it stops ('ended').
    hidden(MediaStreamTrack, '__watchTap', (t, fn) => {
      const st = TS.get(t);
      if (st) (st.tapWatchers || (st.tapWatchers = [])).push(fn);
    });
    tag(MediaStreamTrack, 'MediaStreamTrack');
    global('MediaStreamTrack', MediaStreamTrack);
  }
  // A MediaStreamAudioDestinationNode's track as a media-process source
  // (webaudio.js), or null.
  function tapSource(st) {
    return st.tap && typeof st.tap.source === 'function' ? st.tap.source() : null;
  }
  const newTrack = (kind, src) => new MediaStreamTrack(TOKEN, kind, 'remote ' + kind, src);
  // A track's mute state from the transport (all its clones follow).
  const setMuted = (track, muted) => {
    const st = TS.get(track);
    if (!st) return;
    for (const t of [track, ...(st.clones || [])]) {
      const ts = TS.get(t);
      if (ts.muted === muted || ts.state === 'ended') continue;
      ts.muted = muted;
      t.dispatchEvent(new Event(muted ? 'mute' : 'unmute'));
    }
  };

  let MediaStream = G.MediaStream;
  let remoteStream = () => new MediaStream();
  let addRemoteTrack = (stream, t) => stream.addTrack(t);
  if (typeof MediaStream !== 'function') {
    const link = (stream, t) => { const ts = TS.get(t); if (ts) ts.streams.add(stream); };
    MediaStream = class MediaStream extends EventTarget {
      constructor(arg) {
        super();
        let tracks = [];
        if (arg instanceof MediaStream) tracks = arg.getTracks();
        else if (arg !== undefined) tracks = Array.from(arg);
        if (tracks.some((t) => !(t instanceof MediaStreamTrack))) throw new TypeError("Failed to construct 'MediaStream': Failed to convert value to 'MediaStreamTrack'.");
        MS.set(this, { id: uuid(), tracks: [...new Set(tracks)], watchers: new Set() });
        for (const t of MS.get(this).tracks) link(this, t);
      }
      get id() { return MS.get(this).id; }
      get active() { return MS.get(this).tracks.some((t) => t.readyState === 'live'); }
      getTracks() { return MS.get(this).tracks.slice(); }
      getAudioTracks() { return this.getTracks().filter((t) => t.kind === 'audio'); }
      getVideoTracks() { return this.getTracks().filter((t) => t.kind === 'video'); }
      getTrackById(id) { return this.getTracks().find((t) => t.id === id) || null; }
      addTrack(t) {
        if (!(t instanceof MediaStreamTrack)) throw new TypeError("Failed to execute 'addTrack' on 'MediaStream': parameter 1 is not of type 'MediaStreamTrack'.");
        const s = MS.get(this);
        if (s.tracks.includes(t)) return;
        s.tracks.push(t);
        link(this, t);
        notifyStream(this);
      }
      removeTrack(t) {
        if (!(t instanceof MediaStreamTrack)) throw new TypeError("Failed to execute 'removeTrack' on 'MediaStream': parameter 1 is not of type 'MediaStreamTrack'.");
        const s = MS.get(this);
        if (!s.tracks.includes(t)) return;
        s.tracks = s.tracks.filter((x) => x !== t);
        const ts = TS.get(t);
        if (ts) ts.streams.delete(this);
        notifyStream(this);
      }
      clone() { return new MediaStream(this.getTracks().map((t) => t.clone())); }
    };
    // A remote stream of the peer connection with id `id` (spec: "set the
    // associated remote streams"; fires addtrack/removetrack).
    remoteStream = (id) => {
      const s = new MediaStream();
      MS.get(s).id = id;
      return s;
    };
    addRemoteTrack = (stream, t) => {
      const s = MS.get(stream);
      if (s.tracks.includes(t)) return;
      s.tracks.push(t);
      link(stream, t);
      notifyStream(stream);
      stream.dispatchEvent(new MediaStreamTrackEvent('addtrack', { track: t }));
    };
    RTC.isStream = (v) => v instanceof MediaStream;
    // The tracks media elements can play: [{peer, mid, kind, enabled}].
    RTC.describe = (stream) => MS.get(stream).tracks
      .filter((t) => TS.get(t).state === 'live' && (TS.get(t).src || TS.get(t).local || TS.get(t).pushed || tapSource(TS.get(t))))
      .map((t) => {
        const st = TS.get(t);
        if (st.local) return { source: st.local.source, kind: st.kind, enabled: st.enabled };
        if (st.pushed) return { source: st.pushed.source, kind: st.kind, enabled: st.enabled };
        if (st.tap) return { source: tapSource(st), kind: st.kind, enabled: st.enabled };
        const src = st.src();
        return { peer: src.peer, mid: src.mid, kind: st.kind, enabled: st.enabled };
      });
    RTC.watch = (stream, fn) => {
      const st = MS.get(stream);
      st.watchers.add(fn);
      return () => st.watchers.delete(fn);
    };
    handler(MediaStream.prototype, 'addtrack');
    handler(MediaStream.prototype, 'removetrack');
    tag(MediaStream, 'MediaStream');
    global('MediaStream', MediaStream);
    global('webkitMediaStream', MediaStream);
    var MediaStreamTrackEvent = class MediaStreamTrackEvent extends Event {
      constructor(type, init) {
        if (!init || !(init.track instanceof MediaStreamTrack)) throw new TypeError("Failed to construct 'MediaStreamTrackEvent': Failed to read the 'track' property from 'MediaStreamTrackEventInit': Required member is undefined.");
        super(type, init);
        hidden(this, '__track', init.track);
      }
      get track() { return this.__track; }
    };
    tag(MediaStreamTrackEvent, 'MediaStreamTrackEvent');
    global('MediaStreamTrackEvent', MediaStreamTrackEvent);
  }


  // ------------------------------------------------------- media capture (v3)
  //
  // navigator.mediaDevices: getUserMedia() asks the browser (permission,
  // devices) and gets capture sources; local tracks name their source and
  // media elements and senders play it through the media process. Shapes,
  // messages and defaults follow Chrome 158.
  // https://w3c.github.io/mediacapture-main/

  // source id → { tracks: Set, kind, label, deviceId, groupId, settings, ... }
  const SOURCES = new Map();
  const liveOfSource = (src) => Array.from(src.tracks).filter((t) => TS.get(t).state === 'live');
  const releaseSource = (sourceId) => {
    const src = SOURCES.get(sourceId);
    if (!src || src.released || liveOfSource(src).length) return;
    src.released = true;
    SOURCES.delete(sourceId);
    if (sourceId > 0) N.stopCapture(sourceId);
  };
  RTC.trackSource = (t) => {
    const st = TS.get(t);
    if (!st || st.state !== 'live') return null;
    if (st.pushed) return st.pushed.source || null;
    return st.local ? st.local.source : tapSource(st);
  };
  // A track whose frames the page pushes to media-process source
  // `pushed.source` (a canvas's or media element's capture; see
  // capture.js): `pushed.end()` runs once it and its clones all stopped;
  // `settings()` answers getSettings(); `proto` is its class's prototype.
  RTC.pushedTrack = (kind, label, pushed, settings, proto) => {
    const t = new MediaStreamTrack(TOKEN, kind, label, null);
    const st = TS.get(t);
    pushed.refs = 1;
    st.pushed = pushed;
    st.muted = false;
    if (settings) st.settings = settings;
    if (proto) Object.setPrototypeOf(t, proto);
    return t;
  };
  // `fn(change, enabled)` runs when track `t` is enabled or disabled
  // ('enabled') and once it stops ('ended').
  RTC.watchTrack = (t, fn) => {
    const st = TS.get(t);
    if (st) (st.watchers || (st.watchers = [])).push(fn);
  };
  // Ends track `t` from its source's side (fires `ended`).
  RTC.endTrack = (t) => {
    const st = TS.get(t);
    if (!st || st.state === 'ended') return;
    t.stop();
    t.dispatchEvent(new Event('ended'));
  };
  RTC.trackEnabled = (t) => { const st = TS.get(t); return !!(st && st.enabled); };

  const SUPPORTED = {
    aspectRatio: true, autoGainControl: true, brightness: true, channelCount: true, colorTemperature: true,
    contrast: true, cursor: true, deviceId: true, displaySurface: true, echoCancellation: true, exposureCompensation: true,
    exposureMode: true, exposureTime: true, facingMode: true, focusDistance: true, focusMode: true,
    frameRate: true, groupId: true, height: true, iso: true, latency: true, logicalSurface: true, noiseSuppression: true,
    pan: true, pointsOfInterest: true, resizeMode: true, restrictOwnAudio: true, sampleRate: true, sampleSize: true, saturation: true,
    sharpness: true, suppressLocalAudioPlayback: true, tilt: true, torch: true, voiceIsolation: true,
    whiteBalanceMode: true, width: true, zoom: true,
  };

  class OverconstrainedError extends DOMException {
    constructor(constraint, message) {
      super(message === undefined ? '' : String(message), 'OverconstrainedError');
      hidden(this, '__c', constraint === undefined ? '' : String(constraint));
    }
    get constraint() { return this.__c; }
  }
  tag(OverconstrainedError, 'OverconstrainedError');

  const GUM = "Failed to execute 'getUserMedia' on 'MediaDevices'";
  // Constraint normalization: bare values are ideal; {exact, ideal, min, max}.
  const numC = (v) => {
    if (v === undefined) return undefined;
    if (typeof v === 'number') return { ideal: v };
    if (v !== null && typeof v === 'object') {
      const o = {};
      for (const k of ['min', 'max', 'exact', 'ideal']) if (v[k] !== undefined) o[k] = Number(v[k]);
      return o;
    }
    return undefined;
  };
  const strC = (v) => {
    if (v === undefined) return undefined;
    const list = (x) => (Array.isArray(x) ? x.map(String) : [String(x)]);
    if (typeof v === 'string' || Array.isArray(v)) return { values: list(v), exact: false };
    if (v !== null && typeof v === 'object') {
      if (v.exact !== undefined) return { values: list(v.exact), exact: true };
      if (v.ideal !== undefined) return { values: list(v.ideal), exact: false };
      return { values: [], exact: false };
    }
    return undefined;
  };
  const boolC = (v) => {
    if (v === undefined) return undefined;
    if (typeof v === 'boolean') return [v, false];
    if (v !== null && typeof v === 'object') {
      if (v.exact !== undefined) return [!!v.exact, true];
      if (v.ideal !== undefined) return [!!v.ideal, false];
    }
    return undefined;
  };
  const NUMS = { width: 'width', height: 'height', aspectRatio: 'aspect_ratio', frameRate: 'frame_rate', sampleRate: 'sample_rate', sampleSize: 'sample_size', channelCount: 'channel_count', latency: 'latency' };
  const STRS = { deviceId: 'device_id', groupId: 'group_id', facingMode: 'facing_mode', resizeMode: 'resize_mode' };
  const BOOLS = { echoCancellation: 'echo_cancellation', autoGainControl: 'auto_gain_control', noiseSuppression: 'noise_suppression' };
  function normalizeTrack(c) {
    const out = {};
    for (const k of Object.keys(NUMS)) out[NUMS[k]] = {};
    for (const k of Object.keys(STRS)) out[STRS[k]] = { values: [], exact: false };
    for (const k of Object.keys(BOOLS)) out[BOOLS[k]] = null;
    if (c === true || c === undefined || c === null || typeof c !== 'object') return out;
    // The first advanced set counts as ideal where nothing else says.
    const sets = [c, ...(Array.isArray(c.advanced) ? c.advanced.slice(0, 1) : [])];
    for (let i = sets.length - 1; i >= 0; i--) {
      const set = sets[i];
      if (!set || typeof set !== 'object') continue;
      for (const k of Object.keys(NUMS)) { const v = numC(set[k]); if (v) out[NUMS[k]] = v; }
      for (const k of Object.keys(STRS)) { const v = strC(set[k]); if (v) out[STRS[k]] = v; }
      for (const k of Object.keys(BOOLS)) { const v = boolC(set[k]); if (v) out[BOOLS[k]] = v; }
    }
    return out;
  }
  const wants = (v) => v === true || (v !== null && typeof v === 'object');

  function makeLocalTrack(g) {
    const kind = g.kind === 'VideoInput' ? 'video' : 'audio';
    const t = new MediaStreamTrack(TOKEN, kind, g.label, null);
    const st = TS.get(t);
    st.muted = false;
    st.local = { source: g.source, settings: g.settings, deviceId: g.device_id, groupId: g.group_id, ec: g.echo_cancellation, agc: g.auto_gain_control, ns: g.noise_suppression, constraints: {}, size: null, fps: null, display: g.display || null };
    let src = SOURCES.get(g.source);
    if (!src) { src = { tracks: new Set() }; SOURCES.set(g.source, src); }
    src.tracks.add(t);
    return t;
  }

  // The browser ended a source (device gone, stopped or revoked).
  N.onCaptureEnded = (sourceId) => {
    const src = SOURCES.get(sourceId);
    if (!src) return;
    for (const t of liveOfSource(src)) {
      const st = TS.get(t);
      st.state = 'ended';
      notifyTrack(t);
      queueTask(() => fire(t, new Event('ended')));
    }
    src.released = true;
    SOURCES.delete(sourceId);
  };

  function settingsOf(t) {
    const st = TS.get(t);
    const l = st.local;
    if (!l) return {};
    const d = l.display;
    if (d && st.kind === 'video') {
      const w = l.size ? l.size[0] : l.settings.width;
      const h = l.size ? l.size[1] : l.settings.height;
      return {
        aspectRatio: Math.round((w / h) * 1e4) / 1e4, cursor: d.cursor, deviceId: l.deviceId, displaySurface: d.surface.toLowerCase(),
        frameRate: l.fps || l.settings.fps, height: h, logicalSurface: d.logical, resizeMode: l.size ? 'crop-and-scale' : 'none',
        screenPixelRatio: d.pixel_ratio, width: w,
      };
    }
    if (d) {
      return {
        autoGainControl: false, channelCount: 1, deviceId: l.deviceId, echoCancellation: false, noiseSuppression: false,
        restrictOwnAudio: d.restrict_own_audio, sampleRate: 48000, sampleSize: 16, suppressLocalAudioPlayback: d.suppress_local_audio_playback,
      };
    }
    if (st.kind === 'video') {
      const w = l.size ? l.size[0] : l.settings.width;
      const h = l.size ? l.size[1] : l.settings.height;
      return {
        aspectRatio: Math.round((w / h) * 1e4) / 1e4, deviceId: l.deviceId, frameRate: l.fps || l.settings.fps,
        groupId: l.groupId, height: h, resizeMode: l.size ? 'crop-and-scale' : 'none', width: w,
      };
    }
    return {
      autoGainControl: l.agc, channelCount: 1, deviceId: l.deviceId, echoCancellation: l.ec, groupId: l.groupId,
      latency: 0.01, noiseSuppression: l.ns, sampleRate: 48000, sampleSize: 16, voiceIsolation: false,
    };
  }
  function capabilitiesOf(t) {
    const st = TS.get(t);
    const l = st.local;
    if (!l) return {};
    const d = l.display;
    if (d && st.kind === 'video') {
      const mw = l.settings.max_width || l.settings.width, mh = l.settings.max_height || l.settings.height;
      return {
        aspectRatio: { max: mw, min: 1 / mh }, cursor: [d.cursor], deviceId: l.deviceId, displaySurface: d.surface.toLowerCase(),
        frameRate: { max: l.settings.max_fps || l.settings.fps, min: 1 }, height: { max: mh, min: 1 }, logicalSurface: d.logical,
        resizeMode: ['none', 'crop-and-scale'], width: { max: mw, min: 1 },
      };
    }
    if (d) {
      return {
        autoGainControl: [false], channelCount: { max: 1, min: 1 }, deviceId: l.deviceId, echoCancellation: [false],
        noiseSuppression: [false], sampleRate: { max: 48000, min: 48000 }, sampleSize: { max: 16, min: 16 },
      };
    }
    if (st.kind === 'video') {
      const mw = l.settings.max_width || l.settings.width, mh = l.settings.max_height || l.settings.height;
      return {
        aspectRatio: { max: mw, min: 1 / mh }, deviceId: l.deviceId, frameRate: { max: l.settings.max_fps || l.settings.fps, min: 1 },
        groupId: l.groupId, height: { max: mh, min: 1 }, resizeMode: ['none', 'crop-and-scale'], width: { max: mw, min: 1 },
      };
    }
    return {
      autoGainControl: [true, false], channelCount: { max: 1, min: 1 }, deviceId: l.deviceId,
      echoCancellation: [true, false], groupId: l.groupId, latency: { max: 0.01, min: 0.01 },
      noiseSuppression: [true, false], sampleRate: { max: 48000, min: 48000 }, sampleSize: { max: 16, min: 16 },
      voiceIsolation: [true, false],
    };
  }
  // applyConstraints: what the source can give within its capabilities
  // (sizes are produced by scaling: Chrome's crop-and-scale).
  function applyTo(t, c) {
    const st = TS.get(t);
    const l = st.local;
    const n = normalizeTrack(c);
    const caps = capabilitiesOf(t);
    const within = (r, lo, hi) => {
      if (!r) return true;
      if (r.min !== undefined && r.max !== undefined && r.min > r.max) return false;
      if (r.exact !== undefined && (r.exact < lo || r.exact > hi)) return false;
      if (r.min !== undefined && r.min > hi) return false;
      if (r.max !== undefined && r.max < lo) return false;
      return true;
    };
    if (st.kind === 'video') {
      if (!within(n.width, 1, caps.width.max)) return 'width';
      if (!within(n.height, 1, caps.height.max)) return 'height';
      if (!within(n.frame_rate, 1, caps.frameRate.max)) return 'frameRate';
      if (n.device_id.exact && n.device_id.values.length && !n.device_id.values.includes(l.deviceId)) return 'deviceId';
      const pick = (r, def, max) => {
        let v = r.exact !== undefined ? r.exact : r.ideal !== undefined ? r.ideal : def;
        if (r.min !== undefined) v = Math.max(v, r.min);
        if (r.max !== undefined) v = Math.min(v, r.max);
        return Math.max(1, Math.min(max, Math.round(v)));
      };
      const w = pick(n.width, l.settings.width, caps.width.max);
      const h = pick(n.height, n.width.exact !== undefined || n.width.ideal !== undefined ? Math.round(w * l.settings.height / l.settings.width) : l.settings.height, caps.height.max);
      l.size = w === l.settings.width && h === l.settings.height ? null : [w, h];
      l.fps = pick(n.frame_rate, l.settings.fps, caps.frameRate.max);
      if (l.fps === l.settings.fps) l.fps = null;
    } else {
      if (!within(n.sample_rate, 48000, 48000)) return 'sampleRate';
      if (!within(n.channel_count, 1, 1)) return 'channelCount';
      if (n.device_id.exact && n.device_id.values.length && !n.device_id.values.includes(l.deviceId)) return 'deviceId';
      if (l.display) { l.constraints = c && typeof c === 'object' ? Object.assign({}, c) : {}; return null; }
      if (n.echo_cancellation) l.ec = n.echo_cancellation[0];
      if (n.auto_gain_control) l.agc = n.auto_gain_control[0];
      if (n.noise_suppression) l.ns = n.noise_suppression[0];
    }
    l.constraints = c && typeof c === 'object' ? Object.assign({}, c) : {};
    return null;
  }

  const KIND_NAMES = { audioinput: 'audioinput', videoinput: 'videoinput', audiooutput: 'audiooutput' };
  class MediaDeviceInfo {
    constructor(token, d) {
      if (token !== TOKEN) throw illegal();
      hidden(this, '__d', d);
    }
    get deviceId() { return this.__d.device_id; }
    get kind() { return KIND_NAMES[this.__d.kind] || this.__d.kind; }
    get label() { return this.__d.label; }
    get groupId() { return this.__d.group_id; }
    toJSON() { return { deviceId: this.deviceId, kind: this.kind, label: this.label, groupId: this.groupId }; }
  }
  tag(MediaDeviceInfo, 'MediaDeviceInfo');
  class InputDeviceInfo extends MediaDeviceInfo {
    getCapabilities() {
      if (!this.__d.label) return {};
      if (this.__d.kind === 'videoinput') {
        return { aspectRatio: { max: 1920, min: 1 / 1080 }, deviceId: this.deviceId, facingMode: [], frameRate: { max: 30, min: 1 }, groupId: this.groupId, height: { max: 1080, min: 1 }, resizeMode: ['none', 'crop-and-scale'], width: { max: 1920, min: 1 } };
      }
      return { autoGainControl: [true, false], channelCount: { max: 1, min: 1 }, deviceId: this.deviceId, echoCancellation: [true, false], groupId: this.groupId, latency: { max: 0.01, min: 0.01 }, noiseSuppression: [true, false], sampleRate: { max: 48000, min: 48000 }, sampleSize: { max: 16, min: 16 }, voiceIsolation: [true, false] };
    }
  }
  tag(InputDeviceInfo, 'InputDeviceInfo');

  const DEVICES = new Set();
  N.onDevicesChanged = () => {
    for (const ref of Array.from(DEVICES)) {
      const md = ref.deref();
      if (!md) { DEVICES.delete(ref); continue; }
      fire(md, new Event('devicechange'));
    }
  };

  class MediaDevices extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) throw illegal();
      super();
      DEVICES.add(new WeakRef(this));
    }
    enumerateDevices() {
      const outputs = this.__outputs;
      return new Promise((resolve) => {
        const ok = N.enumerateDevices((json) => {
          let list = [];
          try { list = JSON.parse(json); } catch (e) { list = []; }
          // Outputs selectAudioOutput() exposed replace the unlabeled
          // entry of a page without microphone permission.
          if (outputs && outputs.size) {
            const known = new Set(list.filter((d) => d.kind === 'audiooutput' && d.device_id).map((d) => d.device_id));
            const extra = Array.from(outputs.values()).filter((d) => !known.has(d.device_id));
            list = list.filter((d) => d.kind !== 'audiooutput' || d.device_id).concat(extra);
          }
          resolve(list.map((d) => (d.kind === 'audiooutput' ? new MediaDeviceInfo(TOKEN, d) : new InputDeviceInfo(TOKEN, d))));
        });
        if (!ok) resolve([]);
      });
    }
    // https://w3c.github.io/mediacapture-output/#dom-mediadevices-selectaudiooutput
    // There is one output (the system's default device), so there is no
    // chooser: with a user gesture the page gets the default output (or
    // the one it names, when that one is listed).
    selectAudioOutput(options) {
      if (!N.activation(false)) return Promise.reject(fail("Failed to execute 'selectAudioOutput' on 'MediaDevices': selectAudioOutput() requires transient activation (user gesture).", 'InvalidStateError'));
      if (options !== undefined && options !== null && typeof options !== 'object') return Promise.reject(new TypeError("Failed to execute 'selectAudioOutput' on 'MediaDevices': The provided value is not of type 'AudioOutputOptions'."));
      const want = options && options.deviceId !== undefined ? String(options.deviceId) : '';
      return this.enumerateDevices().then((list) => {
        const outs = list.filter((d) => d.kind === 'audiooutput' && d.deviceId);
        let d = (want && outs.find((x) => x.deviceId === want)) || outs[0];
        let raw = d ? d.__d : null;
        if (!raw) {
          if (!this.__group) hidden(this, '__group', uuid().replace(/-/g, ''));
          raw = { kind: 'audiooutput', device_id: 'default', group_id: this.__group, label: 'Default' };
        }
        if (!this.__outputs) hidden(this, '__outputs', new Map());
        this.__outputs.set(raw.device_id, raw);
        return new MediaDeviceInfo(TOKEN, raw);
      });
    }
    getSupportedConstraints() { return Object.assign({}, SUPPORTED); }
    getUserMedia(constraints) {
      return new Promise((resolve, reject) => {
        if (constraints !== undefined && (constraints === null || typeof constraints !== 'object')) {
          throw new TypeError(`${GUM}: The provided value is not of type 'MediaStreamConstraints'.`);
        }
        const c = constraints || {};
        const audio = wants(c.audio), video = wants(c.video);
        if (!audio && !video) throw new TypeError(`${GUM}: At least one of audio and video must be requested`);
        const request = { audio: audio ? normalizeTrack(c.audio) : null, video: video ? normalizeTrack(c.video) : null };
        for (const k of ['audio', 'video']) {
          const tc = c[k];
          if (tc && typeof tc === 'object' && tc.advanced !== undefined && !Array.isArray(tc.advanced)) {
            throw new TypeError(`${GUM}: Failed to read the 'advanced' property from 'MediaTrackConstraints': The provided value cannot be converted to a sequence.`);
          }
        }
        const sent = N.getUserMedia(JSON.stringify(request), (json) => {
          let r;
          try { r = JSON.parse(json); } catch (e) { r = { error: { name: 'AbortError', message: 'Unknown error' } }; }
          if (r.error) {
            if (r.error.name === 'OverconstrainedError') reject(new OverconstrainedError(r.error.constraint, ''));
            else reject(fail(r.error.message, r.error.name));
            return;
          }
          const tracks = r.tracks.map(makeLocalTrack);
          const s = new MediaStream(tracks);
          for (const t of tracks) {
            const l = TS.get(t).local;
            const tc = c[t.kind];
            if (tc && typeof tc === 'object') l.constraints = Object.assign({}, tc);
          }
          resolve(s);
        });
        if (typeof sent === 'string') {
          const e = JSON.parse(sent).error;
          reject(e.name === 'TypeError' ? new TypeError(`${GUM}: ${e.message}`) : fail(e.message, e.name));
        } else if (!sent) reject(fail('Permission denied', 'NotAllowedError'));
      });
    }
    // https://w3c.github.io/mediacapture-screen-share/#dom-mediadevices-getdisplaymedia
    // The browser shows its picker (screens, windows, tabs); the tracks
    // are local tracks like getUserMedia()'s (their sources are display
    // captures).
    getDisplayMedia() {
      const options = arguments[0];
      return new Promise((resolve, reject) => {
        if (options !== undefined && options !== null && typeof options !== 'object') {
          throw new TypeError(`${GDM}: The provided value is not of type 'DisplayMediaStreamOptions'.`);
        }
        const o = options || {};
        for (const k of Object.keys(DISPLAY_ENUMS)) {
          const v = o[k];
          if (v !== undefined && !DISPLAY_ENUMS[k][1].includes(String(v))) {
            throw new TypeError(`${GDM}: Failed to read the '${k}' property from 'DisplayMediaStreamOptions': The provided value '${String(v)}' is not a valid enum value of type ${DISPLAY_ENUMS[k][0]}.`);
          }
        }
        const controller = o.controller;
        if (controller !== undefined && !(controller instanceof CaptureController)) {
          throw new TypeError(`${GDM}: Failed to read the 'controller' property from 'DisplayMediaStreamOptions': Failed to convert value to 'CaptureController'.`);
        }
        if (!N.fullyActive()) throw fail(`${GDM}: The document is not fully active.`, 'InvalidStateError');
        if (!N.activation(false)) throw fail(`${GDM}: getDisplayMedia() requires transient activation (user gesture).`, 'InvalidStateError');
        const video = o.video === undefined ? true : o.video;
        const audio = o.audio === undefined ? false : o.audio;
        if (!wants(video)) throw new TypeError(`${GDM}: video must be requested`);
        for (const tc of [video, audio]) {
          if (!tc || typeof tc !== 'object') continue;
          if (tc.advanced !== undefined) throw new TypeError(`${GDM}: Advanced constraints are not supported`);
          for (const k of Object.keys(tc)) {
            const v = tc[k];
            if (v !== null && typeof v === 'object' && !Array.isArray(v) && (v.min !== undefined || v.exact !== undefined)) {
              throw new TypeError(`${GDM}: min and exact constraints are not supported (${k})`);
            }
          }
        }
        const surfaceOf = (v) => {
          if (typeof v === 'string') return v;
          if (v && typeof v === 'object' && typeof v.ideal === 'string') return v.ideal;
          if (Array.isArray(v) && v.length) return String(v[0]);
          return null;
        };
        const surface = video && typeof video === 'object' ? surfaceOf(video.displaySurface) : null;
        if (o.monitorTypeSurfaces === 'exclude' && surface === 'monitor') {
          throw new TypeError(`${GDM}: displaySurface 'monitor' was requested with monitorTypeSurfaces 'exclude'`);
        }
        const cs = controller ? CC.get(controller) : null;
        if (cs) {
          if (cs.bound) throw fail(`${GDM}: A CaptureController can only be used once.`, 'InvalidStateError');
          cs.bound = true;
        }
        // The activation is used up: one gesture, one picker (and one
        // delegated capability, as Chrome).
        N.activation(true);
        const ac = audio && typeof audio === 'object' ? audio : {};
        const flag = (v) => (typeof v === 'boolean' ? v : v && typeof v === 'object' && typeof v.ideal === 'boolean' ? v.ideal : false);
        const request = {
          audio: wants(audio) ? normalizeTrack(audio) : null,
          video: normalizeTrack(video),
          display: {
            surface: ['monitor', 'window', 'browser'].includes(surface) ? surface[0].toUpperCase() + surface.slice(1) : null,
            exclude_monitors: o.monitorTypeSurfaces === 'exclude',
            exclude_self: o.selfBrowserSurface === 'exclude',
            exclude_system_audio: o.systemAudio === 'exclude',
            suppress_local_audio_playback: flag(ac.suppressLocalAudioPlayback),
            restrict_own_audio: flag(ac.restrictOwnAudio),
          },
        };
        const failed = (e) => {
          if (cs) cs.closed = true;
          reject(e);
        };
        const sent = N.getDisplayMedia(JSON.stringify(request), (json) => {
          let r;
          try { r = JSON.parse(json); } catch (e) { r = { error: { name: 'AbortError', message: 'Unknown error' } }; }
          if (r.error) {
            if (r.error.name === 'OverconstrainedError') failed(new OverconstrainedError(r.error.constraint, ''));
            else failed(fail(r.error.message, r.error.name));
            return;
          }
          const tracks = r.tracks.map(makeLocalTrack);
          // The video track first.
          tracks.sort((a, b) => (a.kind === b.kind ? 0 : a.kind === 'video' ? -1 : 1));
          for (const t of tracks) {
            const l = TS.get(t).local;
            const tc = t.kind === 'video' ? video : audio;
            if (tc && typeof tc === 'object') l.constraints = Object.assign({}, tc);
          }
          if (cs) {
            cs.track = tracks.find((t) => t.kind === 'video') || null;
            cs.surface = cs.track ? TS.get(cs.track).local.display.surface.toLowerCase() : null;
            // The window of opportunity for setFocusBehavior() closes
            // with this task.
            queueTask(() => { cs.closed = true; });
          }
          resolve(new MediaStream(tracks));
        });
        if (typeof sent === 'string') {
          const e = JSON.parse(sent).error;
          failed(e.name === 'TypeError' ? new TypeError(`${GDM}: ${e.message}`) : fail(e.message, e.name));
        } else if (!sent) failed(fail('Permission denied', 'NotAllowedError'));
      });
    }
    // https://w3c.github.io/mediacapture-handle/identity/#dom-mediadevices-setcapturehandleconfig
    // Stored only: no capturer reads capture handles yet.
    setCaptureHandleConfig(config) {
      const SCH = "Failed to execute 'setCaptureHandleConfig' on 'MediaDevices'";
      if (config !== undefined && config !== null && typeof config !== 'object') {
        throw new TypeError(`${SCH}: The provided value is not of type 'CaptureHandleConfig'.`);
      }
      const c = config || {};
      const handle = c.handle === undefined ? '' : String(c.handle);
      const origins = c.permittedOrigins === undefined ? [] : Array.from(c.permittedOrigins, String);
      if (!N.isTopLevel()) throw fail(`${SCH}: Can only be called from the top-level document.`, 'InvalidStateError');
      if (handle.length > 1024) throw new TypeError(`${SCH}: Handle length exceeds 1024 16-bit characters.`);
      if (origins.includes('*')) {
        if (origins.length > 1) throw fail(`${SCH}: Wildcard only valid in isolation.`, 'NotSupportedError');
      } else {
        for (const s of origins) {
          let u = null;
          try { u = new URL(s); } catch (e) { u = null; }
          if (!u || u.origin === 'null') throw fail(`${SCH}: Invalid origin encountered.`, 'NotSupportedError');
        }
      }
      hidden(this, '__handle', { exposeOrigin: !!c.exposeOrigin, handle, permittedOrigins: origins });
    }
  }

  // https://w3c.github.io/mediacapture-screen-share/#dom-capturecontroller
  const CC = new WeakMap();
  const FOCUS_BEHAVIORS = ['focus-capturing-application', 'focus-captured-surface', 'no-focus-change'];
  class CaptureController extends EventTarget {
    constructor() {
      super();
      CC.set(this, { bound: false, closed: false, track: null, surface: null, focus: null });
    }
    setFocusBehavior(focusBehavior) {
      const SFB = "Failed to execute 'setFocusBehavior' on 'CaptureController'";
      const cs = CC.get(this);
      if (!cs) throw new TypeError('Illegal invocation');
      if (arguments.length < 1) throw new TypeError(`${SFB}: 1 argument required, but only 0 present.`);
      const v = String(focusBehavior);
      if (!FOCUS_BEHAVIORS.includes(v)) {
        throw new TypeError(`${SFB}: The provided value '${v}' is not a valid enum value of type CaptureStartFocusBehavior.`);
      }
      if (cs.closed) throw fail(`${SFB}: The window of opportunity for focus-decision is closed.`, 'InvalidStateError');
      if (cs.track && cs.track.readyState === 'ended') throw fail(`${SFB}: The video track has ended.`, 'InvalidStateError');
      if (cs.surface === 'monitor') throw fail(`${SFB}: The captured display surface must be either a tab or a window.`, 'InvalidStateError');
      cs.focus = v;
      if (cs.track) cs.closed = true;
    }
  }
  tag(CaptureController, 'CaptureController');
  const GDM = "Failed to execute 'getDisplayMedia' on 'MediaDevices'";
  const DISPLAY_ENUMS = {
    selfBrowserSurface: ['SelfCapturePreferenceEnum', ['include', 'exclude']],
    systemAudio: ['SystemAudioPreferenceEnum', ['include', 'exclude']],
    windowAudio: ['WindowAudioPreferenceEnum', ['system', 'window', 'exclude']],
    surfaceSwitching: ['SurfaceSwitchingPreferenceEnum', ['include', 'exclude']],
    monitorTypeSurfaces: ['MonitorTypeSurfacesEnum', ['include', 'exclude']],
    audioSelection: ['AudioSelectionPreferenceEnum', ['preferred']],
  };
  handler(MediaDevices.prototype, 'devicechange');
  tag(MediaDevices, 'MediaDevices');
  RTC.mediaDevicesClass = MediaDevices;
  RTC.newMediaDevices = () => new MediaDevices(TOKEN);

  // Legacy callback forms (Chrome keeps webkitGetUserMedia).
  const legacyGum = function (constraints, success, error) {
    if (arguments.length < 3) throw new TypeError(`Failed to execute 'webkitGetUserMedia' on 'Navigator': 3 arguments required, but only ${arguments.length} present.`);
    if (typeof success !== 'function') throw new TypeError("Failed to execute 'webkitGetUserMedia' on 'Navigator': The callback provided as parameter 2 is not a function.");
    const md = navigator.mediaDevices;
    if (!md) return;
    md.getUserMedia(constraints).then((s) => success(s), (e) => { if (typeof error === 'function') error(e); });
  };
  RTC.legacyGetUserMedia = legacyGum;

  if (typeof G.Navigator === 'function') {
    const devices = new WeakMap();
    Object.defineProperty(Navigator.prototype, 'mediaDevices', {
      configurable: true, enumerable: true,
      get() {
        if (!G.isSecureContext) return undefined;
        let d = devices.get(this);
        if (!d) { d = new MediaDevices(TOKEN); devices.set(this, d); }
        return d;
      },
    });
    for (const name of ['getUserMedia', 'webkitGetUserMedia']) {
      const f = function (constraints, success, error) { return legacyGum.call(this, constraints, success, error); };
      Object.defineProperty(f, 'name', { value: name });
      Object.defineProperty(f, 'length', { value: 3 });
      Object.defineProperty(Navigator.prototype, name, { value: f, writable: true, configurable: true, enumerable: true });
    }
  }
  global('MediaDevices', MediaDevices);
  global('CaptureController', CaptureController);

  // MediaStreamTrackProcessor (mediacapture-transform; on windows, as in
  // Chrome): a video track's frames as a stream of VideoFrames. The frames
  // come from a detached, muted video element playing the track (the
  // media process draws it), sampled at the track's frame rate; the stream
  // closes when the track ends. Audio tracks are not supported yet.
  const MSTP = new WeakMap();
  class MediaStreamTrackProcessor {
    constructor(init) {
      const where = "Failed to construct 'MediaStreamTrackProcessor'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      // Chrome's older form takes the track itself.
      let track = init;
      let max;
      if (!(init instanceof MediaStreamTrack)) {
        if (init === null || (typeof init !== 'object' && typeof init !== 'function')) {
          throw new TypeError(`${where}: The provided value is not of type 'MediaStreamTrackProcessorInit'.`);
        }
        track = init.track;
        if (!(track instanceof MediaStreamTrack)) {
          throw new TypeError(`${where}: Failed to read the 'track' property from 'MediaStreamTrackProcessorInit': Required member is undefined.`);
        }
        if (init.maxBufferSize !== undefined) max = Number(init.maxBufferSize) >>> 0;
      } else if (arguments.length > 1 && arguments[1] !== undefined) {
        max = Number(arguments[1]) >>> 0;
      }
      if (track.readyState === 'ended') throw new TypeError(`${where}: Input track cannot be ended`);
      if (track.kind !== 'video') throw fail(`${where}: Audio tracks are not supported.`, 'NotSupportedError');
      MSTP.set(this, { track, max: Math.max(1, max || 1), readable: null });
    }
    get readable() {
      const s = MSTP.get(this);
      if (!s) throw new TypeError('Illegal invocation');
      if (!s.readable) s.readable = trackFrames(s.track, s.max);
      return s.readable;
    }
  }
  tag(MediaStreamTrackProcessor, 'MediaStreamTrackProcessor');
  const trackFrames = (track, max) => {
    let video = null;
    let timer = 0;
    let done = false;
    let ctl = null;
    let lastTime = -1;
    const finish = () => {
      if (done) return;
      done = true;
      if (timer) clearTimeout(timer);
      timer = 0;
      if (video) { video.srcObject = null; video = null; }
      try { ctl.close(); } catch (_) { /* Already closed or errored. */ }
    };
    const fps = () => {
      const r = track.getSettings().frameRate;
      return r > 0 && r <= 240 ? r : 30;
    };
    const tick = () => {
      timer = 0;
      if (done) return;
      if (track.readyState === 'ended') { finish(); return; }
      const VF = G.VideoFrame;
      if (video && VF && video.readyState >= 2 && ctl.desiredSize > 0 && track.enabled) {
        const t = video.currentTime;
        if (t !== lastTime) {
          lastTime = t;
          try {
            ctl.enqueue(new VF(video, { timestamp: Math.round(performance.now() * 1000) }));
          } catch (_) { /* No picture yet. */ }
        }
      }
      timer = setTimeout(tick, 1000 / fps());
    };
    const stream = new ReadableStream({
      start(c) {
        ctl = c;
        if (track.readyState === 'ended') { finish(); return; }
        RTC.watchTrack(track, (what) => { if (what === 'ended') finish(); });
        const doc = G.document;
        if (doc && typeof doc.createElement === 'function') {
          video = doc.createElement('video');
          video.muted = true;
          video.autoplay = true;
          video.srcObject = new MediaStream([track]);
          const p = video.play && video.play();
          if (p && typeof p.catch === 'function') p.catch(() => {});
        }
        timer = setTimeout(tick, 0);
      },
      cancel() { finish(); },
    }, { highWaterMark: max });
    return stream;
  };
  global('MediaStreamTrackProcessor', MediaStreamTrackProcessor);
  global('MediaDeviceInfo', MediaDeviceInfo);
  global('InputDeviceInfo', InputDeviceInfo);
  global('OverconstrainedError', OverconstrainedError);

  // ------------------------------------------------- descriptions, candidates

  const SDP_TYPES = ['offer', 'pranswer', 'answer', 'rollback'];
  class RTCSessionDescription {
    constructor(init) {
      init = init || {};
      if (init.type === undefined) throw new TypeError("Failed to construct 'RTCSessionDescription': Failed to read the 'type' property from 'RTCSessionDescriptionInit': Required member is undefined.");
      const type = String(init.type);
      if (!SDP_TYPES.includes(type)) throw new TypeError(`Failed to construct 'RTCSessionDescription': Failed to read the 'type' property from 'RTCSessionDescriptionInit': The provided value '${type}' is not a valid enum value of type RTCSdpType.`);
      hidden(this, '__d', { type, sdp: init.sdp === undefined || init.sdp === null ? '' : String(init.sdp) });
    }
    get type() { return this.__d.type; }
    get sdp() { return this.__d.sdp; }
    toJSON() { return { type: this.type, sdp: this.sdp }; }
  }
  tag(RTCSessionDescription, 'RTCSessionDescription');
  const desc = (d) => (d ? new RTCSessionDescription(d) : null);
  // The same object while the description is unchanged (attributes are
  // compared by identity).
  const cachedDesc = (s, key) => {
    const d = s.desc && s.desc[key];
    if (!d) return null;
    s.descCache = s.descCache || {};
    const c = s.descCache[key];
    if (c && c.type === d.type && c.sdp === d.sdp) return c;
    return (s.descCache[key] = new RTCSessionDescription(d));
  };

  class RTCIceCandidate {
    constructor(init) {
      init = init || {};
      const candidate = init.candidate === undefined ? '' : String(init.candidate);
      const sdpMid = init.sdpMid === undefined || init.sdpMid === null ? null : String(init.sdpMid);
      const idx = init.sdpMLineIndex === undefined || init.sdpMLineIndex === null ? null : (Number(init.sdpMLineIndex) & 0xffff);
      if (sdpMid === null && idx === null) throw new TypeError("Failed to construct 'RTCIceCandidate': sdpMid and sdpMLineIndex are both null.");
      const ufrag = init.usernameFragment === undefined || init.usernameFragment === null ? null : String(init.usernameFragment);
      const fields = candidate ? JSON.parse(N.parseCandidate(candidate) || 'null') : null;
      hidden(this, '__c', { candidate, sdpMid, sdpMLineIndex: idx, usernameFragment: ufrag, f: fields || {} });
    }
    get candidate() { return this.__c.candidate; }
    get sdpMid() { return this.__c.sdpMid; }
    get sdpMLineIndex() { return this.__c.sdpMLineIndex; }
    get usernameFragment() { return this.__c.usernameFragment; }
    get foundation() { return this.__c.f.foundation ?? null; }
    get component() { return this.__c.f.component ?? null; }
    get priority() { return this.__c.f.priority ?? null; }
    get address() { return this.__c.f.address ?? null; }
    get protocol() { return this.__c.f.protocol ?? null; }
    get port() { return this.__c.f.port ?? null; }
    get type() { return this.__c.f.type ?? null; }
    get tcpType() { return this.__c.f.tcpType ?? null; }
    get relatedAddress() { return this.__c.f.relatedAddress ?? null; }
    get relatedPort() { return this.__c.f.relatedPort ?? null; }
    get relayProtocol() { return null; }
    get url() { return null; }
    toJSON() {
      return { candidate: this.candidate, sdpMid: this.sdpMid, sdpMLineIndex: this.sdpMLineIndex, usernameFragment: this.usernameFragment ?? '' };
    }
  }
  tag(RTCIceCandidate, 'RTCIceCandidate');

  // ------------------------------------------------------------- events

  class RTCPeerConnectionIceEvent extends Event {
    constructor(type, init) {
      init = init || {};
      super(type, init);
      hidden(this, '__i', { candidate: init.candidate || null, url: init.url ?? null });
    }
    get candidate() { return this.__i.candidate; }
    get url() { return this.__i.url; }
  }
  tag(RTCPeerConnectionIceEvent, 'RTCPeerConnectionIceEvent');

  class RTCPeerConnectionIceErrorEvent extends Event {
    constructor(type, init) {
      init = init || {};
      super(type, init);
      hidden(this, '__i', {
        address: init.address ?? null, port: init.port ?? null, url: init.url ?? '',
        errorCode: Number(init.errorCode) || 0, errorText: init.errorText === undefined ? '' : String(init.errorText),
      });
    }
    get address() { return this.__i.address; }
    get port() { return this.__i.port; }
    get url() { return this.__i.url; }
    get errorCode() { return this.__i.errorCode; }
    get errorText() { return this.__i.errorText; }
  }
  tag(RTCPeerConnectionIceErrorEvent, 'RTCPeerConnectionIceErrorEvent');

  class RTCError extends DOMException {
    constructor(init, message) {
      init = init || {};
      super(message === undefined ? '' : String(message), 'OperationError');
      hidden(this, '__e', {
        errorDetail: String(init.errorDetail), sdpLineNumber: init.sdpLineNumber ?? null,
        sctpCauseCode: init.sctpCauseCode ?? null, receivedAlert: init.receivedAlert ?? null, sentAlert: init.sentAlert ?? null,
      });
    }
    get errorDetail() { return this.__e.errorDetail; }
    get sdpLineNumber() { return this.__e.sdpLineNumber; }
    get sctpCauseCode() { return this.__e.sctpCauseCode; }
    get receivedAlert() { return this.__e.receivedAlert; }
    get sentAlert() { return this.__e.sentAlert; }
  }
  tag(RTCError, 'RTCError');

  class RTCErrorEvent extends Event {
    constructor(type, init) {
      if (!init || !(init.error instanceof RTCError)) throw new TypeError("Failed to construct 'RTCErrorEvent': Failed to read the 'error' property from 'RTCErrorEventInit': Required member is undefined.");
      super(type, init);
      hidden(this, '__e', init.error);
    }
    get error() { return this.__e; }
  }
  tag(RTCErrorEvent, 'RTCErrorEvent');

  // ------------------------------------------------------------- transports

  class RTCIceTransport extends EventTarget {
    constructor(token, pc) {
      if (token !== TOKEN) throw illegal();
      super();
      hidden(this, '__pc', pc);
    }
    get role() { const s = PCS.get(this.__pc); return s.negotiated ? (s.controlling ? 'controlling' : 'controlled') : 'unknown'; }
    get state() { return PCS.get(this.__pc).ice; }
    get gatheringState() { return PCS.get(this.__pc).gathering; }
    getLocalCandidates() { return PCS.get(this.__pc).localCandidates.slice(); }
    getRemoteCandidates() { return PCS.get(this.__pc).remoteCandidates.slice(); }
    getSelectedCandidatePair() { return null; }
    getLocalParameters() { return null; }
    getRemoteParameters() { return null; }
  }
  for (const e of ['statechange', 'gatheringstatechange', 'selectedcandidatepairchange']) handler(RTCIceTransport.prototype, e);
  tag(RTCIceTransport, 'RTCIceTransport');

  class RTCDtlsTransport extends EventTarget {
    constructor(token, pc) {
      if (token !== TOKEN) throw illegal();
      super();
      hidden(this, '__pc', pc);
      hidden(this, '__ice', new RTCIceTransport(TOKEN, pc));
    }
    get iceTransport() { return this.__ice; }
    get state() { return PCS.get(this.__pc).dtls; }
    getRemoteCertificates() { return []; }
  }
  handler(RTCDtlsTransport.prototype, 'statechange');
  handler(RTCDtlsTransport.prototype, 'error');
  tag(RTCDtlsTransport, 'RTCDtlsTransport');

  class RTCSctpTransport extends EventTarget {
    constructor(token, pc) {
      if (token !== TOKEN) throw illegal();
      super();
      hidden(this, '__pc', pc);
    }
    get transport() { return PCS.get(this.__pc).dtlsTransport; }
    get state() { const s = PCS.get(this.__pc); return s.closed ? 'closed' : s.dtls === 'connected' ? 'connected' : 'connecting'; }
    get maxMessageSize() { return PCS.get(this.__pc).maxMessageSize; }
    get maxChannels() { const s = PCS.get(this.__pc); return s.dtls === 'connected' ? 65535 : null; }
  }
  handler(RTCSctpTransport.prototype, 'statechange');
  tag(RTCSctpTransport, 'RTCSctpTransport');

  // ------------------------------------------------------------- certificates

  const CERTS = new WeakMap();
  class RTCCertificate {
    constructor(token, id, fingerprint, expires) {
      if (token !== TOKEN) throw illegal();
      CERTS.set(this, { id, fingerprint, expires });
    }
    get expires() { return CERTS.get(this).expires; }
    getFingerprints() { return [{ algorithm: 'sha-256', value: CERTS.get(this).fingerprint }]; }
  }
  tag(RTCCertificate, 'RTCCertificate');

  // ------------------------------------------------------------- RTP objects

  const capabilities = (kind, sender) => {
    const k = String(kind);
    const r = N.capabilities(k, sender);
    return r === null ? null : JSON.parse(r);
  };
  let paramsId = 0;
  let NEXT_SENDER = 1;
  // Tells the media process what this sender sends (its track's source,
  // enabled flag and encoding parameters), once the transport named the
  // section (`sender` event).
  function syncSender(sender) {
    const ss = sender.__s;
    const s = PCS.get(ss.pc);
    if (!s || s.closed || ss.t.mid === null || !ss.token) return;
    const track = ss.track;
    const source = track ? RTC.trackSource(track) : null;
    const enc = ss.encodings[0] || {};
    N.sendMedia(s.id, ss.t.index, ss.key, source === null ? -1 : source, track ? RTC.trackEnabled(track) : false, JSON.stringify({
      active: enc.active !== false, maxBitrate: enc.maxBitrate === undefined ? null : enc.maxBitrate,
      maxFramerate: enc.maxFramerate === undefined ? null : enc.maxFramerate,
      scaleResolutionDownBy: enc.scaleResolutionDownBy === undefined ? 1 : enc.scaleResolutionDownBy,
      degradationPreference: ss.degradation || 'balanced',
    }), track ? track.id : '');
  }
  function watchTrack(sender, track) {
    const ss = sender.__s;
    if (ss.watched) { const st = TS.get(ss.watched); if (st && st.senders) st.senders.delete(ss.watch); }
    ss.watched = null;
    if (!track) return;
    const st = TS.get(track);
    if (!st.senders) st.senders = new Set();
    st.senders.add(ss.watch);
    ss.watched = track;
  }
  class RTCRtpSender {
    constructor(token, pc, t) {
      if (token !== TOKEN) throw illegal();
      const ss = { pc, t, track: null, tid: '', key: NEXT_SENDER++, token: false, streams: [], id: uuid(), encodings: [{ active: true }], watched: null };
      hidden(this, '__s', ss);
      ss.watch = () => syncSender(this);
    }
    get track() { return this.__s.track; }
    get transport() { const s = PCS.get(this.__s.pc); return this.__s.t.mid === null ? null : s.dtlsTransport; }
    get rtcpTransport() { return null; }
    get dtmf() { return null; }
    get transform() { return null; }
    set transform(v) {}
    static getCapabilities(kind) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getCapabilities' on 'RTCRtpSender': 1 argument required, but only 0 present.");
      return capabilities(kind, true);
    }
    getParameters() {
      const ss = this.__s;
      ss.tid = uuid();
      const t = ss.t;
      return {
        codecs: t.codecs(),
        headerExtensions: (t.extensions || []).map((e) => ({ id: e.id, uri: e.uri, encrypted: false })),
        rtcp: { cname: ss.t.mid === null ? '' : (PCS.get(ss.pc).cname || ''), reducedSize: !!t.rsize },
        encodings: ss.encodings.map((e) => {
          const o = { active: e.active !== false };
          if (e.maxBitrate !== undefined) o.maxBitrate = e.maxBitrate;
          if (e.maxFramerate !== undefined) o.maxFramerate = e.maxFramerate;
          if (ss.t.kind === 'video') o.scaleResolutionDownBy = e.scaleResolutionDownBy === undefined ? 1 : e.scaleResolutionDownBy;
          o.adaptivePtime = false; o.networkPriority = e.networkPriority || 'low'; o.priority = e.priority || 'low';
          return o;
        }),
        transactionId: ss.tid,
        degradationPreference: ss.degradation || 'balanced',
      };
    }
    setParameters(p) {
      const ss = this.__s;
      const op = "Failed to execute 'setParameters' on 'RTCRtpSender'";
      if (PCS.get(ss.pc).closed) return Promise.reject(fail(`${op}: The peer connection is closed.`, 'InvalidStateError'));
      if (ss.t.stopped) return Promise.reject(fail(`${op}: The transceiver is stopped.`, 'InvalidStateError'));
      if (!p || p.transactionId !== ss.tid || !Array.isArray(p.encodings) || p.encodings.length !== ss.encodings.length) {
        return Promise.reject(fail(`${op}: Read-only field modified in setParameters().`, 'InvalidModificationError'));
      }
      for (const e of p.encodings) {
        if (ss.t.kind !== 'video') continue;
        if (e.scaleResolutionDownBy !== undefined && !(Number(e.scaleResolutionDownBy) >= 1)) {
          return Promise.reject(new RangeError(`${op}: Attempted to set RtpParameters scale_resolution_down_by to an invalid value. scale_resolution_down_by must be >= 1.0`));
        }
        if (e.maxFramerate !== undefined && !(Number(e.maxFramerate) >= 0)) {
          return Promise.reject(new RangeError(`${op}: Attempted to set RtpParameters max_framerate to an invalid value. max_framerate must be >= 0.0`));
        }
      }
      // The parameters stay usable until the event loop turns (spec).
      const tid = ss.tid;
      queueTask(() => { if (ss.tid === tid) ss.tid = ''; });
      const video = ss.t.kind === 'video';
      ss.encodings = p.encodings.map((e) => {
        const o = { active: e.active === undefined ? true : !!e.active };
        if (e.maxBitrate !== undefined) o.maxBitrate = Number(e.maxBitrate) >>> 0;
        // Audio senders drop the video-only members (Chrome).
        if (video && e.maxFramerate !== undefined) o.maxFramerate = Number(e.maxFramerate);
        if (video && e.scaleResolutionDownBy !== undefined) o.scaleResolutionDownBy = Number(e.scaleResolutionDownBy);
        if (e.priority !== undefined) o.priority = String(e.priority);
        if (e.networkPriority !== undefined) o.networkPriority = String(e.networkPriority);
        return o;
      });
      if (p.degradationPreference !== undefined) ss.degradation = String(p.degradationPreference);
      syncSender(this);
      return Promise.resolve();
    }
    replaceTrack(track) {
      if (track !== null && !(track instanceof MediaStreamTrack)) return Promise.reject(new TypeError("Failed to execute 'replaceTrack' on 'RTCRtpSender': parameter 1 is not of type 'MediaStreamTrack'."));
      const ss = this.__s;
      if (PCS.get(ss.pc).closed) return Promise.reject(fail("Failed to execute 'replaceTrack' on 'RTCRtpSender': The peer connection is closed.", 'InvalidStateError'));
      if (track && track.kind !== ss.t.kind) return Promise.reject(new TypeError("Failed to execute 'replaceTrack' on 'RTCRtpSender': Track kind does not match transceiver kind"));
      if (ss.t.stopped) return Promise.reject(fail("Failed to execute 'replaceTrack' on 'RTCRtpSender': The transceiver is stopped.", 'InvalidStateError'));
      ss.track = track;
      watchTrack(this, track);
      syncSender(this);
      return Promise.resolve();
    }
    setStreams(...streams) {
      const ss = this.__s;
      if (PCS.get(ss.pc).closed) throw fail("Failed to execute 'setStreams' on 'RTCRtpSender': The peer connection is closed.", 'InvalidStateError');
      ss.streams = streams.map((x) => x.id);
      updateNegotiationNeeded(ss.pc);
    }
    getStats() { return this.__s.pc.getStats(); }
    createEncodedStreams() { throw fail("Failed to execute 'createEncodedStreams' on 'RTCRtpSender': Encoded audio streams not supported", 'InvalidStateError'); }
  }
  tag(RTCRtpSender, 'RTCRtpSender');

  class RTCRtpReceiver {
    constructor(token, pc, t, kind) {
      if (token !== TOKEN) throw illegal();
      hidden(this, '__r', { pc, t, track: newTrack(kind, () => ({ peer: PCS.get(pc).id, mid: t.mid })), hint: null, jitter: null });
    }
    get track() { return this.__r.track; }
    get transport() { const s = PCS.get(this.__r.pc); return this.__r.t.mid === null ? null : s.dtlsTransport; }
    get rtcpTransport() { return null; }
    get playoutDelayHint() { return this.__r.hint; }
    set playoutDelayHint(v) { this.__r.hint = v; }
    get jitterBufferTarget() { return this.__r.jitter; }
    set jitterBufferTarget(v) { this.__r.jitter = v; }
    get transform() { return null; }
    set transform(v) {}
    static getCapabilities(kind) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getCapabilities' on 'RTCRtpReceiver': 1 argument required, but only 0 present.");
      return capabilities(kind, false);
    }
    getParameters() {
      const t = this.__r.t;
      return {
        codecs: t.codecs(),
        headerExtensions: (t.extensions || []).map((e) => ({ id: e.id, uri: e.uri, encrypted: false })),
        rtcp: { reducedSize: !!t.rsize },
      };
    }
    // https://w3c.github.io/webrtc-pc/#dom-rtcrtpreceiver-getsynchronizationsources
    getContributingSources() { return sourcesOf(this, true); }
    getSynchronizationSources() { return sourcesOf(this, false); }
    getStats() { return this.__r.pc.getStats(); }
    createEncodedStreams() { throw fail("Failed to execute 'createEncodedStreams' on 'RTCRtpReceiver': Encoded audio streams not supported", 'InvalidStateError'); }
  }
  tag(RTCRtpReceiver, 'RTCRtpReceiver');

  // Sources of the last 10 s, newest first (timestamps on the epoch clock,
  // as Chrome: performance.timeOrigin + performance.now()).
  function sourcesOf(receiver, contributing) {
    const r = receiver.__r;
    const s = PCS.get(r.pc);
    if (!s || r.t.mid === null) return [];
    let list;
    try { list = JSON.parse(N.sources(s.id, r.t.mid)); } catch (e) { return []; }
    const now = Date.now();
    return list.filter((x) => x.contributing === contributing && now - x.timestamp <= 10000).map((x) => {
      const o = { timestamp: x.timestamp, source: x.source, rtpTimestamp: x.rtpTimestamp };
      if (r.t.kind === 'audio') o.audioLevel = x.audioLevel === null || x.audioLevel === undefined ? 0 : Math.pow(10, -x.audioLevel / 20);
      return o;
    });
  }

  const DIRECTIONS = ['sendrecv', 'sendonly', 'recvonly', 'inactive', 'stopped'];
  class RTCRtpTransceiver {
    constructor(token, pc, index, kind) {
      if (token !== TOKEN) throw illegal();
      const st = { pc, index, kind, mid: null, direction: 'sendrecv', current: null, stopped: false, negotiatedCodecs: [] };
      st.codecs = () => st.negotiatedCodecs.map((c) => {
        const o = { clockRate: c.clockRate, mimeType: c.mimeType, payloadType: c.payloadType };
        if (c.channels) o.channels = c.channels;
        if (c.sdpFmtpLine) o.sdpFmtpLine = c.sdpFmtpLine;
        return o;
      });
      hidden(this, '__t', st);
      hidden(this, '__sender', new RTCRtpSender(TOKEN, pc, st));
      hidden(this, '__receiver', new RTCRtpReceiver(TOKEN, pc, st, kind));
    }
    get mid() { return this.__t.mid; }
    get sender() { return this.__sender; }
    get receiver() { return this.__receiver; }
    get stopped() { return this.__t.stopped; }
    get direction() { return this.__t.stopped ? 'stopped' : this.__t.direction; }
    set direction(v) {
      const d = String(v);
      if (!DIRECTIONS.includes(d)) return;
      if (d === 'stopped') throw new TypeError("Failed to set the 'direction' property on 'RTCRtpTransceiver': The provided value 'stopped' is not an allowed value.");
      if (PCS.get(this.__t.pc).closed) throw fail("Failed to set the 'direction' property on 'RTCRtpTransceiver': The peer connection is closed.", 'InvalidStateError');
      if (this.__t.stopped) throw fail("Failed to set the 'direction' property on 'RTCRtpTransceiver': The transceiver is stopped.", 'InvalidStateError');
      if (d === this.__t.direction) return;
      this.__t.direction = d;
      N.setDirection(PCS.get(this.__t.pc).id, this.__t.index, d);
      updateNegotiationNeeded(this.__t.pc);
    }
    get currentDirection() { return this.__t.stopped ? 'stopped' : this.__t.current; }
    stop() {
      if (PCS.get(this.__t.pc).closed) throw fail("Failed to execute 'stop' on 'RTCRtpTransceiver': The peer connection is closed.", 'InvalidStateError');
      if (this.__t.stopped) return;
      this.__t.stopped = true;
      N.stopTransceiver(PCS.get(this.__t.pc).id, this.__t.index);
      this.__receiver.track.stop();
      updateNegotiationNeeded(this.__t.pc);
    }
    setCodecPreferences(codecs) {
      const caps = capabilities(this.__t.kind, false).codecs;
      for (const c of Array.from(codecs || [])) {
        const ok = caps.some((k) => k.mimeType.toLowerCase() === String(c.mimeType).toLowerCase() && k.clockRate === c.clockRate && (k.sdpFmtpLine || '') === (c.sdpFmtpLine || ''));
        if (!ok) throw fail("Failed to execute 'setCodecPreferences' on 'RTCRtpTransceiver': Invalid codec preferences: Missing codec from codec capabilities.", 'InvalidModificationError');
      }
    }
    getHeaderExtensionsToNegotiate() { return capabilities(this.__t.kind, false).headerExtensions; }
    setHeaderExtensionsToNegotiate() {}
    getNegotiatedHeaderExtensions() { return []; }
  }
  tag(RTCRtpTransceiver, 'RTCRtpTransceiver');

  class RTCTrackEvent extends Event {
    constructor(type, init) {
      if (!init || !init.receiver || !init.track || !init.transceiver) throw new TypeError("Failed to construct 'RTCTrackEvent': Failed to read the 'receiver' property from 'RTCTrackEventInit': Required member is undefined.");
      super(type, init);
      hidden(this, '__e', { receiver: init.receiver, track: init.track, streams: Object.freeze(Array.from(init.streams || [])), transceiver: init.transceiver });
    }
    get receiver() { return this.__e.receiver; }
    get track() { return this.__e.track; }
    get streams() { return this.__e.streams; }
    get transceiver() { return this.__e.transceiver; }
  }
  tag(RTCTrackEvent, 'RTCTrackEvent');

  class RTCDTMFSender extends EventTarget {
    constructor() { throw illegal(); }
  }
  tag(RTCDTMFSender, 'RTCDTMFSender');

  // ------------------------------------------------------------- stats

  class RTCStatsReport {
    constructor(token, entries) {
      if (token !== TOKEN) throw illegal();
      hidden(this, '__m', new Map(entries));
    }
    get size() { return this.__m.size; }
    entries() { return this.__m.entries(); }
    keys() { return this.__m.keys(); }
    values() { return this.__m.values(); }
    get(k) { return this.__m.get(k); }
    has(k) { return this.__m.has(k); }
    forEach(cb, thisArg) { this.__m.forEach((v, k) => cb.call(thisArg, v, k, this)); }
    [Symbol.iterator]() { return this.__m.entries(); }
  }
  tag(RTCStatsReport, 'RTCStatsReport');

  // ------------------------------------------------------------- data channels

  const DCS = new WeakMap();
  const MAX_BUFFERED = 16 * 1024 * 1024;
  let nextChannel = 1;
  const dcState = (o) => { const s = DCS.get(o); if (!s) throw new TypeError('Illegal invocation'); return s; };

  class RTCDataChannel extends EventTarget {
    constructor(token, pc, init) {
      if (token !== TOKEN) throw illegal();
      super();
      DCS.set(this, Object.assign({
        pc, channel: 0, readyState: 'connecting', buffered: 0, threshold: 0, binaryType: 'arraybuffer',
      }, init));
    }
    get label() { return dcState(this).label; }
    get ordered() { return dcState(this).ordered; }
    get maxPacketLifeTime() { return dcState(this).maxPacketLifeTime; }
    get maxRetransmits() { return dcState(this).maxRetransmits; }
    get protocol() { return dcState(this).protocol; }
    get negotiated() { return dcState(this).negotiated; }
    get id() { return dcState(this).id; }
    get readyState() { return dcState(this).readyState; }
    get bufferedAmount() { return dcState(this).buffered; }
    get bufferedAmountLowThreshold() { return dcState(this).threshold; }
    set bufferedAmountLowThreshold(v) { dcState(this).threshold = Number(v) >>> 0; }
    get binaryType() { return dcState(this).binaryType; }
    set binaryType(v) {
      const t = String(v);
      if (t === 'blob' || t === 'arraybuffer') dcState(this).binaryType = t;
    }
    get reliable() { const s = dcState(this); return s.maxPacketLifeTime === null && s.maxRetransmits === null; }
    send(data) {
      const s = dcState(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'send' on 'RTCDataChannel': 1 argument required, but only 0 present.");
      if (s.readyState !== 'open') throw fail("Failed to execute 'send' on 'RTCDataChannel': RTCDataChannel.readyState is not 'open'", 'InvalidStateError');
      let payload, size;
      if (typeof data === 'string') { payload = data; size = utf8Length(data); }
      else if (data instanceof ArrayBuffer) { payload = data.slice(0); size = data.byteLength; }
      else if (ArrayBuffer.isView(data)) {
        payload = data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
        size = data.byteLength;
      } else if (typeof Blob === 'function' && data instanceof Blob) {
        payload = data; size = data.size;
      } else { payload = String(data); size = utf8Length(payload); }
      const max = PCS.get(s.pc).maxMessageSize;
      if (max !== null && size > max) throw new TypeError(`Failed to execute 'send' on 'RTCDataChannel': RTCDataChannel message too large: ${size} bytes exceeds the maximum of ${max} bytes`);
      if (s.buffered + size > MAX_BUFFERED) {
        throw fail("Failed to execute 'send' on 'RTCDataChannel': RTCDataChannel send queue is full", 'OperationError');
      }
      s.buffered += size;
      const id = PCS.get(s.pc).id;
      // Blobs are read first; later messages wait for them (order kept).
      if (typeof payload === 'string' || payload instanceof ArrayBuffer) {
        if (!s.reading) { N.send(id, s.channel, payload); return; }
        s.tail = s.tail.then(() => { if (s.readyState === 'open') N.send(id, s.channel, payload); });
        return;
      }
      s.reading = (s.reading || 0) + 1;
      s.tail = (s.tail || Promise.resolve()).then(() => payload.arrayBuffer()).then((ab) => {
        if (s.readyState === 'open') N.send(id, s.channel, ab);
      }, () => {}).finally(() => { s.reading--; });
    }
    close() {
      const s = dcState(this);
      if (s.readyState === 'closing' || s.readyState === 'closed') return;
      s.readyState = 'closing';
      N.closeChannel(PCS.get(s.pc).id, s.channel);
      queueTask(() => fire(this, new Event('closing')));
    }
  }
  for (const e of ['open', 'bufferedamountlow', 'error', 'closing', 'close', 'message']) handler(RTCDataChannel.prototype, e);
  tag(RTCDataChannel, 'RTCDataChannel');

  class RTCDataChannelEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'RTCDataChannelEvent': 2 arguments required, but only " + arguments.length + ' present.');
      if (!init || !(init.channel instanceof RTCDataChannel)) throw new TypeError("Failed to construct 'RTCDataChannelEvent': Failed to read the 'channel' property from 'RTCDataChannelEventInit': Required member is undefined.");
      super(type, init);
      hidden(this, '__c', init.channel);
    }
    get channel() { return this.__c; }
  }
  tag(RTCDataChannelEvent, 'RTCDataChannelEvent');

  const closeChannel = (dc, error) => {
    const s = DCS.get(dc);
    if (s.readyState === 'closed') return;
    const wasOpen = s.readyState;
    s.readyState = 'closed';
    s.buffered = 0;
    if (error && wasOpen !== 'closing') {
      const e = new RTCError({ errorDetail: 'sctp-failure', sctpCauseCode: 12 }, 'Transport channel closed');
      fire(dc, new RTCErrorEvent('error', { error: e }));
    }
    fire(dc, new Event('close'));
  };

  // ------------------------------------------------------------- RTCPeerConnection

  const PCS = new WeakMap();
  const BY_ID = new Map();
  const pcState = (o) => { const s = PCS.get(o); if (!s) throw new TypeError('Illegal invocation'); return s; };

  const urlProblem = (url) => {
    const m = /^(stuns?|turns?):(.*)$/.exec(url);
    if (!m) return 'scheme';
    const rest = m[2].split('?')[0];
    if (!rest || rest.startsWith('//') || rest.includes('@')) return 'parse';
    const q = m[2].split('?')[1];
    if (q !== undefined && !/^transport=(udp|tcp)$/.test(q)) return 'parse';
    // host[:port] with an IPv6 address in brackets; port 1-65535.
    let host, port;
    if (rest.startsWith('[')) {
      const end = rest.indexOf(']');
      if (end < 0) return 'parse';
      host = rest.slice(1, end);
      const after = rest.slice(end + 1);
      if (after && !after.startsWith(':')) return 'parse';
      port = after ? after.slice(1) : undefined;
    } else {
      const parts = rest.split(':');
      if (parts.length > 2) return 'parse';
      [host, port] = parts;
    }
    if (!host) return 'parse';
    if (port !== undefined && (!/^\d{1,5}$/.test(port) || Number(port) < 1 || Number(port) > 65535)) return 'parse';
    return null;
  };

  function normalizeConfig(config, ctor) {
    const where = ctor ? "Failed to construct 'RTCPeerConnection'" : `Failed to execute 'setConfiguration' ${PC}`;
    config = config === undefined || config === null ? {} : config;
    if (typeof config !== 'object') throw new TypeError(`${where}: The provided value is not of type 'RTCConfiguration'.`);
    const enumv = (name, values, def) => {
      const v = config[name];
      if (v === undefined) return def;
      const s = String(v);
      if (!values.includes(s)) throw new TypeError(`${where}: Failed to read the '${name}' property from 'RTCConfiguration': The provided value '${s}' is not a valid enum value of type ${name === 'bundlePolicy' ? 'RTCBundlePolicy' : name === 'rtcpMuxPolicy' ? 'RTCRtcpMuxPolicy' : 'RTCIceTransportPolicy'}.`);
      return s;
    };
    const servers = [];
    if (config.iceServers === null || (config.iceServers !== undefined && typeof config.iceServers !== 'object')) {
      throw new TypeError(`${where}: Failed to read the 'iceServers' property from 'RTCConfiguration': The provided value cannot be converted to a sequence.`);
    }
    if (config.iceServers !== undefined) {
      for (const s of Array.from(config.iceServers)) {
        if (!s || s.urls === undefined) throw new TypeError(`${where}: Failed to read the 'iceServers' property from 'RTCConfiguration': Failed to read the 'urls' property from 'RTCIceServer': Required member is undefined.`);
        const urls = typeof s.urls === 'string' ? [s.urls] : Array.from(s.urls, String);
        for (const u of urls) {
          const p = urlProblem(u);
          if (p === 'scheme') throw fail(`${where}: '${u}' is not a valid stun or turn URL.`, 'SyntaxError');
          if (p) throw fail(`${where}: ICE server parsing failed: Invalid transport parameter in ICE URI`, 'SyntaxError');
          if (/^turns?:/.test(u)) {
            if (s.username === undefined || s.credential === undefined) {
              throw fail(`${where}: Both username and credential are required when the URL scheme is "turn" or "turns".`, 'InvalidAccessError');
            }
            if (String(s.credential) === '') throw fail(`${where}: Invalid credential: empty.`, 'InvalidAccessError');
            if (utf8Length(String(s.username)) > 509) throw fail(`${where}: Invalid username: longer than 509 bytes.`, 'InvalidAccessError');
          }
        }
        const o = { urls };
        if (s.username !== undefined) o.username = String(s.username);
        if (s.credential !== undefined) o.credential = String(s.credential);
        servers.push(o);
      }
    }
    const certs = config.certificates === undefined ? [] : Array.from(config.certificates);
    for (const c of certs) {
      if (!(c instanceof RTCCertificate)) throw new TypeError(`${where}: Failed to read the 'certificates' property from 'RTCConfiguration': Failed to convert value to 'RTCCertificate'.`);
      if (c.expires <= Date.now()) throw fail(`${where}: Expired certificate(s).`, 'InvalidAccessError');
    }
    let pool = config.iceCandidatePoolSize === undefined ? 0 : Number(config.iceCandidatePoolSize);
    if (!Number.isFinite(pool) || pool < 0 || pool > 255) throw new TypeError(`${where}: Failed to read the 'iceCandidatePoolSize' property from 'RTCConfiguration': Value is outside the 'octet' value range.`);
    // Chrome's key order (JSON.stringify(getConfiguration()) is fingerprinted).
    return {
      alwaysNegotiateDataChannels: !!config.alwaysNegotiateDataChannels,
      bundlePolicy: enumv('bundlePolicy', ['balanced', 'max-compat', 'max-bundle'], 'balanced'),
      certificates: certs,
      encodedInsertableStreams: !!config.encodedInsertableStreams,
      iceCandidatePoolSize: pool | 0,
      iceServers: servers,
      iceTransportPolicy: enumv('iceTransportPolicy', ['relay', 'all'], 'all'),
      rtcpMuxPolicy: enumv('rtcpMuxPolicy', ['negotiate', 'require'], 'require'),
    };
  }

  const connectionStateOf = (s) => {
    if (s.closed) return 'closed';
    if (s.ice === 'failed' || s.dtls === 'failed') return 'failed';
    if (s.ice === 'disconnected') return 'disconnected';
    if ((s.ice === 'connected' || s.ice === 'completed') && s.dtls === 'connected') return 'connected';
    if (s.ice === 'new' && s.dtls === 'new') return 'new';
    return 'connecting';
  };

  function setIce(pc, state) {
    const s = PCS.get(pc);
    if (s.closed || s.ice === state) return;
    s.iceNext = null;
    // An agent that found its pair and finished checking at once still
    // passes through 'connected' (as in Chrome; tests wait for it), for a
    // task of its own: a page awaiting 'connected' sees it.
    if (state === 'completed' && (s.ice === 'new' || s.ice === 'checking')) {
      setIce(pc, 'connected');
      s.iceNext = 'completed';
      queueTask(() => {
        if (s.iceNext === 'completed') setIce(pc, 'completed');
      });
      return;
    }
    s.ice = state;
    fire(pc, new Event('iceconnectionstatechange'));
    fire(s.dtlsTransport.iceTransport, new Event('statechange'));
    updateConnection(pc);
  }
  function updateConnection(pc) {
    const s = PCS.get(pc);
    const c = connectionStateOf(s);
    if (c === s.connection) return;
    s.connection = c;
    fire(pc, new Event('connectionstatechange'));
  }
  function setGathering(pc, state) {
    const s = PCS.get(pc);
    if (s.closed || s.gathering === state) return;
    s.gathering = state;
    fire(pc, new Event('icegatheringstatechange'));
    fire(s.dtlsTransport.iceTransport, new Event('gatheringstatechange'));
  }
  function setSignaling(pc, state) {
    const s = PCS.get(pc);
    if (s.signaling === state) return;
    s.signaling = state;
    fire(pc, new Event('signalingstatechange'));
  }

  // https://w3c.github.io/webrtc-pc/#dfn-update-the-negotiation-needed-flag
  function updateNegotiationNeeded(pc) {
    const s = PCS.get(pc);
    if (s.closed || s.chain.length > 0) return;
    queueTask(() => {
      if (s.closed || s.chain.length > 0) return;
      const st = JSON.parse(N.state(s.id));
      if (st.signaling !== 'stable' || !st.negotiationNeeded) { s.needed = false; return; }
      if (s.needed) return;
      s.needed = true;
      fire(pc, new Event('negotiationneeded'));
    });
  }

  // The senders' identities (track id, streams) for our descriptions.
  function syncIdentities(pc) {
    const s = PCS.get(pc);
    for (const tr of s.transceivers) {
      if (!tr) continue;
      const ss = tr.sender.__s;
      N.setSender(s.id, tr.__t.index, ss.track ? ss.track.id : ss.id, JSON.stringify(ss.streams));
    }
  }

  // The operations chain.
  function chain(pc, name, op) {
    const s = PCS.get(pc);
    if (s.closed) return Promise.reject(fail(exec(name, "The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError'));
    const p = new Promise((resolve, reject) => {
      const run = () => {
        Promise.resolve().then(op).then(resolve, reject).finally(() => {
          s.chain.shift();
          if (s.chain.length) s.chain[0]();
          else updateNegotiationNeeded(pc);
        });
      };
      s.chain.push(run);
      if (s.chain.length === 1) run();
    });
    return p;
  }


  function applyState(pc, result) {
    const s = PCS.get(pc);
    const st = JSON.parse(N.state(s.id));
    s.desc = st;
    s.maxMessageSize = st.sctp === null ? null : st.sctp;
    s.cname = st.cname;
    s.canTrickle = st.canTrickle;
    st.transceivers.forEach((t, i) => {
      let tr = s.transceivers[i];
      if (!tr) {
        tr = new RTCRtpTransceiver(TOKEN, pc, i, t.kind);
        tr.__t.direction = t.direction;
        s.transceivers[i] = tr;
      }
      tr.__t.mid = t.mid;
      tr.__t.current = t.currentDirection;
      tr.__t.negotiatedCodecs = t.codecs;
      tr.__t.streams = t.streams || [];
      tr.__t.extensions = t.extensions || [];
      tr.__t.rsize = !!t.rsize;
      // A receiver that stopped receiving mutes its track.
      if (!(t.currentDirection === 'recvonly' || t.currentDirection === 'sendrecv')) setMuted(tr.receiver.track, true);
      if (t.stopped && !tr.__t.stopped) { tr.__t.stopped = true; tr.receiver.track.stop(); }
    });
    if (result && result.negotiated && st.sctp !== null && !s.sctp) s.sctp = new RTCSctpTransport(TOKEN, pc);
    // Channels made before negotiation get their ids when SCTP opens.
    return st;
  }

  function startGatheringIfNeeded(pc, result) {
    const s = PCS.get(pc);
    if (s.gathering === 'new' && s.desc && s.desc.local) {
      setGathering(pc, 'gathering');
      if (result && result.offline) queueTask(() => gathered(pc));
    }
  }
  function gathered(pc) {
    const s = PCS.get(pc);
    if (s.closed || s.gathering === 'complete') return;
    setGathering(pc, 'complete');
    fire(pc, new RTCPeerConnectionIceEvent('icecandidate', { candidate: null }));
  }

  function fireTracks(pc, indices) {
    const s = PCS.get(pc);
    for (const i of indices) {
      const tr = s.transceivers[i];
      if (!tr || s.tracked.has(tr)) continue;
      s.tracked.add(tr);
      const track = tr.receiver.track;
      // The remote streams named by a=msid: one MediaStream per id.
      const streams = (tr.__t.streams || []).map((id) => {
        let stream = s.remoteStreams.get(id);
        if (!stream) { stream = remoteStream(id); s.remoteStreams.set(id, stream); }
        return stream;
      });
      for (const stream of streams) addRemoteTrack(stream, track);
      fire(pc, new RTCTrackEvent('track', { receiver: tr.receiver, track, streams, transceiver: tr }));
    }
  }

  const normDesc = (d, op) => {
    if (d === undefined || d === null) return null;
    if (typeof d !== 'object') throw new TypeError(exec(op, "The provided value is not of type 'RTCSessionDescriptionInit'."));
    const type = d.type === undefined ? undefined : String(d.type);
    if (type !== undefined && !SDP_TYPES.includes(type)) throw new TypeError(exec(op, `Failed to read the 'type' property from 'RTCSessionDescriptionInit': The provided value '${type}' is not a valid enum value of type RTCSdpType.`));
    return { type, sdp: d.sdp === undefined || d.sdp === null ? '' : String(d.sdp) };
  };

  class RTCPeerConnection extends EventTarget {
    constructor(config) {
      if (!new.target) throw new TypeError("Failed to construct 'RTCPeerConnection': Please use the 'new' operator, this DOM object constructor cannot be called as a function.");
      const cfg = normalizeConfig(config, true);
      super();
      const cert = cfg.certificates[0];
      const id = N.create(JSON.stringify({
        iceServers: cfg.iceServers.map((s) => ({ urls: typeof s.urls === 'string' ? [s.urls] : s.urls, username: s.username, credential: s.credential })),
        iceTransportPolicy: cfg.iceTransportPolicy,
        certificate: cert ? CERTS.get(cert).id : undefined,
      }));
      const s = {
        id, config: cfg, closed: false, signaling: 'stable', gathering: 'new', ice: 'new', dtls: 'new', connection: 'new',
        chain: [], needed: false, desc: null, transceivers: [], channels: new Map(), tracked: new Set(), remoteStreams: new Map(),
        localCandidates: [], remoteCandidates: [], sctp: null, maxMessageSize: null, canTrickle: null,
        ready: false, readyWaiters: [], negotiated: false, controlling: false, statsWaiters: new Map(), nextStats: 1,
        pendingCandidates: [],
      };
      PCS.set(this, s);
      s.dtlsTransport = new RTCDtlsTransport(TOKEN, this);
      BY_ID.set(id, this);
      const st = JSON.parse(N.state(id));
      s.desc = st;
      if (st.ready) s.ready = true;
    }

    get localDescription() { const s = pcState(this); return cachedDesc(s, 'pendingLocal') || cachedDesc(s, 'currentLocal'); }
    get currentLocalDescription() { return cachedDesc(pcState(this), 'currentLocal'); }
    get pendingLocalDescription() { return cachedDesc(pcState(this), 'pendingLocal'); }
    get remoteDescription() { const s = pcState(this); return cachedDesc(s, 'pendingRemote') || cachedDesc(s, 'currentRemote'); }
    get currentRemoteDescription() { return cachedDesc(pcState(this), 'currentRemote'); }
    get pendingRemoteDescription() { return cachedDesc(pcState(this), 'pendingRemote'); }
    get signalingState() { return pcState(this).signaling; }
    get iceGatheringState() { return pcState(this).gathering; }
    get iceConnectionState() { const s = pcState(this); return s.closed ? 'closed' : s.ice; }
    get connectionState() { return pcState(this).connection; }
    get canTrickleIceCandidates() { return pcState(this).canTrickle; }
    get sctp() { return pcState(this).sctp; }

    static generateCertificate(keygen) {
      if (arguments.length < 1) return Promise.reject(new TypeError("Failed to execute 'generateCertificate' on 'RTCPeerConnection': 1 argument required, but only 0 present."));
      const alg = typeof keygen === 'string' ? { name: keygen } : (keygen || {});
      const name = String(alg.name || '').toUpperCase();
      const where = "Failed to execute 'generateCertificate' on 'RTCPeerConnection'";
      if (name === 'ECDSA') {
        if (alg.namedCurve !== 'P-256') return Promise.reject(fail(`${where}: The 1st argument provided is an AlgorithmIdentifier, but it has an unsupported parameter.`, 'NotSupportedError'));
      } else if (name === 'RSASSA-PKCS1-V1_5') {
        // Only ECDSA P-256 certificates are made (Chrome's default).
        return Promise.reject(fail(`${where}: The 1st argument provided is an AlgorithmIdentifier, but RSA certificates are not supported.`, 'NotSupportedError'));
      } else if (name === 'AES-GCM' || name === 'AES-CBC' || name === 'AES-CTR') {
        return Promise.reject(new TypeError(`${where}: AesKeyGenParams: length: Missing required property`));
      } else {
        return Promise.reject(fail(`${where}: The 1st argument provided is an AlgorithmIdentifier with a supported algorithm name, but the parameters are not supported.`, 'NotSupportedError'));
      }
      const days = 30;
      return new Promise((resolve, reject) => {
        const id = N.certificate(days);
        CERT_WAIT.set(id, { resolve, reject });
      });
    }

    getConfiguration() {
      const c = pcState(this).config;
      return Object.assign({}, c, { certificates: c.certificates.slice(), iceServers: c.iceServers.map((s) => Object.assign({}, s)) });
    }
    setConfiguration(config) {
      const s = pcState(this);
      if (s.closed) throw fail(exec('setConfiguration', "The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
      const c = normalizeConfig(config, false);
      if (c.bundlePolicy !== s.config.bundlePolicy || c.rtcpMuxPolicy !== s.config.rtcpMuxPolicy) {
        throw fail(exec('setConfiguration', 'Attempted to modify the PeerConnection\'s configuration in an unsupported way.'), 'InvalidModificationError');
      }
      c.certificates = s.config.certificates;
      s.config = c;
    }

    createOffer(a, b, c) {
      // Legacy callback form: (success, failure, options).
      if (typeof a === 'function') {
        this.createOffer(c).then(a, b);
        return Promise.resolve();
      }
      const options = a || {};
      return chain(this, 'createOffer', async () => {
        const s = PCS.get(this);
        await waitReady(s);
        if (s.closed) throw fail(exec('createOffer', "The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
        syncIdentities(this);
        const r = JSON.parse(N.offer(s.id, JSON.stringify(options)));
        applyState(this);
        if (r.error) throw mkErr('createOffer', r.error);
        // A dictionary, keys in Chrome's order.
        return { sdp: r.sdp, type: 'offer' };
      });
    }

    createAnswer(a, b) {
      if (typeof a === 'function') {
        this.createAnswer().then(a, b);
        return Promise.resolve();
      }
      return chain(this, 'createAnswer', async () => {
        const s = PCS.get(this);
        await waitReady(s);
        syncIdentities(this);
        const r = JSON.parse(N.answer(s.id));
        if (r.error) throw mkErr('createAnswer', r.error);
        return { sdp: r.sdp, type: 'answer' };
      });
    }

    setLocalDescription(d, ok, err) {
      if (typeof ok === 'function') {
        this.setLocalDescription(d).then(ok, err);
        return Promise.resolve();
      }
      let init;
      try { init = normDesc(d, 'setLocalDescription'); } catch (e) { return Promise.reject(e); }
      return chain(this, 'setLocalDescription', async () => {
        const s = PCS.get(this);
        if (!s.ready) await waitReady(s);
        let type = init ? init.type : undefined;
        let sdp = init ? init.sdp : '';
        // Implicit: make the description (https://w3c.github.io/webrtc-pc/#dom-peerconnection-setlocaldescription).
        if (type === undefined || ((type === 'offer' || type === 'answer' || type === 'pranswer') && sdp === '')) {
          if (type === undefined) type = (s.signaling === 'stable' || s.signaling === 'have-local-offer' || s.signaling === 'have-remote-pranswer') ? 'offer' : 'answer';
          syncIdentities(this);
          const r = JSON.parse(type === 'offer' ? N.offer(s.id, '{}') : N.answer(s.id));
          if (r.error) throw mkErr('setLocalDescription', r.error);
          sdp = r.sdp;
        }
        const r = JSON.parse(N.setLocal(s.id, type, sdp));
        if (r.error) throw mkErr('setLocalDescription', r.error);
        afterDescription(this, r);
      });
    }

    setRemoteDescription(d, ok, err) {
      if (typeof ok === 'function') {
        this.setRemoteDescription(d).then(ok, err);
        return Promise.resolve();
      }
      if (arguments.length < 1) return Promise.reject(new TypeError(exec('setRemoteDescription', '1 argument required, but only 0 present.')));
      let init;
      try { init = normDesc(d, 'setRemoteDescription'); } catch (e) { return Promise.reject(e); }
      if (!init || init.type === undefined) return Promise.reject(new TypeError(exec('setRemoteDescription', "Failed to read the 'type' property from 'RTCSessionDescriptionInit': Required member is undefined.")));
      return chain(this, 'setRemoteDescription', async () => {
        const s = PCS.get(this);
        if (!s.ready) await waitReady(s);
        const r = JSON.parse(N.setRemote(s.id, init.type, init.sdp));
        if (r.error) throw mkErr('setRemoteDescription', r.error);
        afterDescription(this, r);
        // Candidates that arrived before the description.
        const queued = s.pendingCandidates.splice(0);
        for (const q of queued) q();
      });
    }

    addIceCandidate(c, ok, err) {
      if (typeof ok === 'function') {
        this.addIceCandidate(c).then(ok, err);
        return Promise.resolve();
      }
      let init = c;
      if (init instanceof RTCIceCandidate) init = { candidate: init.candidate, sdpMid: init.sdpMid, sdpMLineIndex: init.sdpMLineIndex, usernameFragment: init.usernameFragment };
      init = init === undefined || init === null ? {} : init;
      const candidate = init.candidate === undefined || init.candidate === null ? '' : String(init.candidate);
      const sdpMid = init.sdpMid === undefined || init.sdpMid === null ? null : String(init.sdpMid);
      const idx = init.sdpMLineIndex === undefined || init.sdpMLineIndex === null ? null : Number(init.sdpMLineIndex);
      if (candidate !== '' && sdpMid === null && idx === null) return Promise.reject(new TypeError(exec('addIceCandidate', 'Candidate missing values for both sdpMid and sdpMLineIndex')));
      const ufrag = init.usernameFragment === undefined || init.usernameFragment === null || init.usernameFragment === '' ? null : String(init.usernameFragment);
      return chain(this, 'addIceCandidate', () => {
        const s = PCS.get(this);
        const r = JSON.parse(N.addCandidate(s.id, candidate, sdpMid, idx, ufrag));
        if (r.error) throw mkErr('addIceCandidate', r.error);
        if (candidate) {
          try { s.remoteCandidates.push(new RTCIceCandidate({ candidate, sdpMid, sdpMLineIndex: idx, usernameFragment: ufrag })); } catch (e) { /* malformed */ }
        }
        applyState(this);
      });
    }

    restartIce() { updateNegotiationNeeded(this); }

    createDataChannel(label, init) {
      const s = pcState(this);
      const op = (m) => exec('createDataChannel', m);
      if (arguments.length < 1) throw new TypeError(op('1 argument required, but only 0 present.'));
      if (s.closed) throw fail(op("The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
      init = init || {};
      const lbl = String(label);
      const protocol = init.protocol === undefined ? '' : String(init.protocol);
      const u16 = (v, name) => {
        if (v === undefined || v === null) return null;
        const n = Number(v);
        if (!Number.isFinite(n) || n < 0 || n > 65535) throw new TypeError(op(`Failed to read the '${name}' property from 'RTCDataChannelInit': Value is outside the 'unsigned short' value range.`));
        return Math.trunc(n);
      };
      const mpl = u16(init.maxPacketLifeTime, 'maxPacketLifeTime');
      const mr = u16(init.maxRetransmits, 'maxRetransmits');
      const negotiated = !!init.negotiated;
      const id = u16(init.id, 'id');
      if (utf8Length(lbl) > 65535) throw new TypeError(op('RTCDataChannel label too long'));
      if (utf8Length(protocol) > 65535) throw new TypeError(op('RTCDataChannel protocol too long'));
      if (mpl !== null && mr !== null) throw new TypeError(op('RTCDataChannel cannot have both max retransmits and max lifetime'));
      if (negotiated && id === null) throw new TypeError(op('RTCDataChannel must have id set if negotiated is true'));
      if (id !== null && id > 65534) throw new TypeError(op('RTCDataChannel cannot have id > 65534'));
      if (negotiated) {
        for (const other of s.channels.values()) {
          if (DCS.get(other).id === id && DCS.get(other).readyState !== 'closed') throw fail(op(`RTCDataChannel is already in use with id ${id}`), 'OperationError');
        }
      }
      const channel = nextChannel++;
      const dc = new RTCDataChannel(TOKEN, this, {
        channel, label: lbl, protocol, ordered: init.ordered === undefined ? true : !!init.ordered,
        maxPacketLifeTime: mpl, maxRetransmits: mr, negotiated, id: negotiated ? id : null,
      });
      s.channels.set(channel, dc);
      const first = !s.wantedData;
      s.wantedData = true;
      N.channel(s.id, channel, JSON.stringify({ label: lbl, protocol, ordered: DCS.get(dc).ordered, maxPacketLifeTime: mpl, maxRetransmits: mr, negotiated, id }));
      if (first) updateNegotiationNeeded(this);
      return dc;
    }

    addTransceiver(trackOrKind, init) {
      const s = pcState(this);
      const op = (m) => exec('addTransceiver', m);
      if (arguments.length < 1) throw new TypeError(op('1 argument required, but only 0 present.'));
      let kind, track = null;
      if (trackOrKind instanceof MediaStreamTrack) { track = trackOrKind; kind = track.kind; }
      else {
        kind = String(trackOrKind);
        if (kind !== 'audio' && kind !== 'video') throw new TypeError(op("The argument provided as parameter 1 is not a valid MediaStreamTrack kind ('audio' or 'video')."));
      }
      if (s.closed) throw fail(op("The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
      init = init || {};
      const direction = init.direction === undefined ? 'sendrecv' : String(init.direction);
      if (!['sendrecv', 'sendonly', 'recvonly', 'inactive'].includes(direction)) throw new TypeError(op(`Failed to read the 'direction' property from 'RTCRtpTransceiverInit': The provided value '${direction}' is not a valid enum value of type RTCRtpTransceiverDirection.`));
      const r = N.addTransceiver(s.id, kind, direction);
      if (typeof r !== 'number') { const e = JSON.parse(r).error; throw fail(op(e.message), e.name); }
      const tr = new RTCRtpTransceiver(TOKEN, this, r, kind);
      tr.__t.direction = direction;
      if (track) { tr.sender.__s.track = track; watchTrack(tr.sender, track); }
      if (init.streams !== undefined) tr.sender.__s.streams = Array.from(init.streams, (x) => x.id);
      if (Array.isArray(init.sendEncodings) && init.sendEncodings.length) {
        const e = Object.assign({ active: true }, init.sendEncodings[0]);
        if (kind !== 'video') { delete e.maxFramerate; delete e.scaleResolutionDownBy; }
        tr.sender.__s.encodings = [e];
      }
      s.transceivers[r] = tr;
      updateNegotiationNeeded(this);
      return tr;
    }

    addTrack(track, ...streams) {
      const s = pcState(this);
      if (!(track instanceof MediaStreamTrack)) throw new TypeError(exec('addTrack', "parameter 1 is not of type 'MediaStreamTrack'."));
      if (s.closed) throw fail(exec('addTrack', "The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
      if (this.getSenders().some((x) => x.track === track)) throw fail(exec('addTrack', 'A sender already exists for the track.'), 'InvalidAccessError');
      // An unused transceiver of the kind (also one a remote offer made)
      // sends it (JSEP: addTrack reuses it and makes it send).
      const reuse = s.transceivers.find((t) => t && !t.__t.stopped && t.__t.kind === track.kind && t.sender.track === null && !t.__t.sendUsed);
      if (reuse) {
        reuse.sender.__s.track = track;
        reuse.__t.sendUsed = true;
        reuse.sender.__s.streams = streams.map((x) => x.id);
        watchTrack(reuse.sender, track);
        const d = reuse.__t.direction;
        if (d === 'recvonly' || d === 'inactive') {
          reuse.__t.direction = d === 'recvonly' ? 'sendrecv' : 'sendonly';
          N.setDirection(s.id, reuse.__t.index, reuse.__t.direction);
        }
        syncSender(reuse.sender);
        updateNegotiationNeeded(this);
        return reuse.sender;
      }
      const tr = this.addTransceiver(track, { direction: 'sendrecv', streams });
      tr.__t.sendUsed = true;
      return tr.sender;
    }
    removeTrack(sender) {
      const s = pcState(this);
      if (!(sender instanceof RTCRtpSender)) throw new TypeError(exec('removeTrack', "parameter 1 is not of type 'RTCRtpSender'."));
      if (s.closed) throw fail(exec('removeTrack', "The RTCPeerConnection's signalingState is 'closed'."), 'InvalidStateError');
      if (sender.__s.pc !== this) throw fail(exec('removeTrack', 'The sender was not created by this peer connection.'), 'InvalidAccessError');
      if (sender.__s.track === null) return;
      sender.__s.track = null;
      watchTrack(sender, null);
      syncSender(sender);
      const t = sender.__s.t;
      if (!t.stopped) {
        const d = t.direction;
        const next = d === 'sendrecv' ? 'recvonly' : d === 'sendonly' ? 'inactive' : d;
        if (next !== d) { t.direction = next; N.setDirection(s.id, t.index, next); }
      }
      updateNegotiationNeeded(this);
    }
    getSenders() { return pcState(this).transceivers.filter((t) => t && !t.__t.stopped).map((t) => t.sender); }
    getReceivers() { return pcState(this).transceivers.filter((t) => t && !t.__t.stopped).map((t) => t.receiver); }
    getTransceivers() { return pcState(this).transceivers.filter(Boolean); }
    getLocalStreams() { return []; }
    getRemoteStreams() { return []; }
    addStream(stream) { for (const t of stream.getTracks()) this.addTrack(t, stream); }
    removeStream() {}
    createDTMFSender() { throw fail(exec('createDTMFSender', 'No audio track is available.'), 'NotSupportedError'); }

    getStats(selector) {
      const s = pcState(this);
      if (selector !== undefined && selector !== null && !(selector instanceof MediaStreamTrack)) {
        // Legacy callback form: getStats(callback) is not supported.
        if (typeof selector === 'function') return Promise.reject(fail(exec('getStats', 'Legacy getStats() is not supported.'), 'NotSupportedError'));
      }
      return new Promise((resolve) => {
        const req = s.nextStats++;
        s.statsWaiters.set(req, resolve);
        if (s.closed) { s.statsWaiters.delete(req); resolve(buildStats(this, {})); return; }
        N.stats(s.id, req);
      });
    }

    close() {
      const s = pcState(this);
      if (s.closed) return;
      s.closed = true;
      s.signaling = 'closed';
      s.ice = 'closed';
      s.connection = 'closed';
      N.close(s.id);
      queueTask(() => BY_ID.delete(s.id));
      for (const tr of s.transceivers) if (tr) { tr.__t.stopped = true; tr.receiver.track.stop(); }
      for (const dc of s.channels.values()) {
        const d = DCS.get(dc);
        if (d.readyState !== 'closed') queueTask(() => closeChannel(dc, false));
      }
      for (const [, w] of s.statsWaiters) w(buildStats(this, {}));
      s.statsWaiters.clear();
    }
  }
  for (const e of ['negotiationneeded', 'icecandidate', 'signalingstatechange', 'iceconnectionstatechange', 'connectionstatechange', 'icegatheringstatechange', 'icecandidateerror', 'track', 'datachannel', 'addstream', 'removestream']) {
    handler(RTCPeerConnection.prototype, e);
  }
  tag(RTCPeerConnection, 'RTCPeerConnection');

  const CERT_WAIT = new Map();

  function waitReady(s) {
    if (s.ready) return Promise.resolve();
    return new Promise((resolve) => s.readyWaiters.push(resolve));
  }

  function afterDescription(pc, r) {
    const s = PCS.get(pc);
    const st = applyState(pc, r);
    if (r.negotiated) {
      s.negotiated = true;
      if (s.dtls === 'new') { s.dtls = 'connecting'; fire(s.dtlsTransport, new Event('statechange')); updateConnection(pc); }
    }
    setSignaling(pc, st.signaling);
    startGatheringIfNeeded(pc, r);
    if (st.signaling === 'stable') {
      s.needed = false;
      // The negotiated codecs may have changed: the senders follow.
      for (const tr of s.transceivers) if (tr) syncSender(tr.sender);
    }
    if (r.tracks && r.tracks.length) fireTracks(pc, r.tracks);
  }

  function buildStats(pc, d) {
    const now = performance.timeOrigin + performance.now();
    const s = PCS.get(pc);
    const entries = [];
    let i = 1;
    for (const dc of s.channels.values()) {
      const c = DCS.get(dc);
      entries.push(['D' + (i++), {
        id: 'D' + (i - 1), timestamp: now, type: 'data-channel', bytesReceived: c.bytesReceived || 0, bytesSent: c.bytesSent || 0,
        dataChannelIdentifier: c.id === null ? undefined : c.id, label: c.label, messagesReceived: c.messagesReceived || 0,
        messagesSent: c.messagesSent || 0, protocol: c.protocol, state: c.readyState,
      }]);
    }
    entries.push(['P', { id: 'P', timestamp: now, type: 'peer-connection', dataChannelsClosed: d.dataChannelsClosed || 0, dataChannelsOpened: d.dataChannelsOpened || 0 }]);
    if (s.negotiated) {
      entries.push(['T01', {
        id: 'T01', timestamp: now, type: 'transport', bytesReceived: d.bytesReceived || 0, bytesSent: d.bytesSent || 0,
        packetsReceived: d.packetsReceived || 0, packetsSent: d.packetsSent || 0, dtlsState: d.dtlsState || s.dtls,
        iceRole: s.controlling ? 'controlling' : 'controlled', iceState: s.ice, selectedCandidatePairChanges: 0,
      }]);
      const tr = entries[entries.length - 1][1];
      if (d.tlsVersion) tr.tlsVersion = d.tlsVersion;
      if (d.dtlsCipher) tr.dtlsCipher = d.dtlsCipher;
      if (d.srtpCipher) tr.srtpCipher = d.srtpCipher;
      if (d.local) {
        entries.push(['I' + d.local.port, {
          id: 'I' + d.local.port, timestamp: now, type: 'local-candidate', transportId: 'T01', address: d.local.address,
          candidateType: d.local.candidateType, port: d.local.port, priority: d.local.priority, protocol: 'udp',
        }]);
      }
    }
    for (const m of d.inbound || []) inboundStats(s, m, now, entries);
    for (const m of d.outbound || []) outboundStats(s, m, now, entries);
    if (s.negotiated && d.availableOutgoingBitrate) {
      const pair = entries.find((e) => e[0] === 'T01');
      if (pair) pair[1].availableOutgoingBitrate = d.availableOutgoingBitrate;
    }
    // Chrome orders by id.
    entries.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    return new RTCStatsReport(TOKEN, entries);
  }

  // inbound-rtp, its codec and remote-outbound-rtp (Chrome's ids and
  // members), and media-playout for audio.
  function inboundStats(s, m, now, entries) {
    if (!m.ssrc) return;
    const tr = s.transceivers.find((t) => t && t.__t.mid === m.mid);
    const video = m.kind === 'video';
    const K = video ? 'V' : 'A';
    const id = 'IT01' + K + m.ssrc;
    const codec = tr && m.payloadType !== null ? (tr.__t.negotiatedCodecs || []).find((c) => c.payloadType === m.payloadType) : null;
    const codecId = codec ? 'CIT01_' + codec.payloadType + (codec.sdpFmtpLine ? '_' + codec.sdpFmtpLine : '') : undefined;
    if (codec) {
      const c = { id: codecId, timestamp: now, type: 'codec', transportId: 'T01', payloadType: codec.payloadType, mimeType: codec.mimeType, clockRate: codec.clockRate };
      if (codec.channels) c.channels = codec.channels;
      if (codec.sdpFmtpLine) c.sdpFmtpLine = codec.sdpFmtpLine;
      entries.push([codecId, c]);
    }
    const r = {
      id, timestamp: now, type: 'inbound-rtp', ssrc: m.ssrc, kind: m.kind, transportId: 'T01', codecId,
      jitter: m.jitter, packetsLost: m.packetsLost, trackIdentifier: tr ? tr.receiver.track.id : '', mid: m.mid,
      packetsReceived: m.packetsReceived, packetsDiscarded: 0, fecPacketsReceived: 0, fecPacketsDiscarded: 0,
      bytesReceived: m.bytesReceived, headerBytesReceived: m.headerBytesReceived,
      jitterBufferDelay: m.jitterBufferDelay, jitterBufferTargetDelay: m.jitterBufferTargetDelay,
      jitterBufferMinimumDelay: m.jitterBufferMinimumDelay, jitterBufferEmittedCount: m.jitterBufferEmittedCount,
      nackCount: m.nackCount,
    };
    if (m.lastPacketReceivedTimestamp) r.lastPacketReceivedTimestamp = m.lastPacketReceivedTimestamp;
    if (m.remote) r.remoteId = 'RO' + K + m.ssrc;
    if (video) {
      Object.assign(r, {
        framesReceived: m.framesReceived, framesDecoded: m.framesDecoded, keyFramesDecoded: m.keyFramesDecoded,
        framesDropped: m.framesDropped, framesRendered: m.framesRendered, totalDecodeTime: m.totalDecodeTime,
        totalProcessingDelay: m.jitterBufferDelay + m.totalDecodeTime, totalAssemblyTime: 0,
        framesAssembledFromMultiplePackets: 0, totalInterFrameDelay: m.totalInterFrameDelay,
        totalSquaredInterFrameDelay: m.totalSquaredInterFrameDelay, pauseCount: 0, totalPausesDuration: 0,
        freezeCount: m.freezeCount, totalFreezesDuration: m.totalFreezesDuration,
        firCount: m.firCount, pliCount: m.pliCount,
      });
      if (m.frameWidth) { r.frameWidth = m.frameWidth; r.frameHeight = m.frameHeight; }
    } else {
      Object.assign(r, {
        totalSamplesReceived: m.totalSamplesReceived, concealedSamples: m.concealedSamples,
        silentConcealedSamples: m.silentConcealedSamples, concealmentEvents: m.concealmentEvents,
        insertedSamplesForDeceleration: m.insertedSamplesForDeceleration,
        removedSamplesForAcceleration: m.removedSamplesForAcceleration, audioLevel: m.audioLevel,
        totalAudioEnergy: m.totalAudioEnergy, totalSamplesDuration: m.totalSamplesDuration, playoutId: 'AP',
      });
      entries.push(['AP', {
        id: 'AP', timestamp: now, type: 'media-playout', kind: 'audio', synthesizedSamplesDuration: m.concealedSamples / 48000,
        synthesizedSamplesEvents: m.concealmentEvents, totalSamplesDuration: m.totalSamplesDuration,
        totalPlayoutDelay: m.jitterBufferDelay, totalSamplesCount: m.totalSamplesReceived,
      }]);
    }
    entries.push([id, r]);
    if (m.remote) {
      entries.push(['RO' + K + m.ssrc, {
        id: 'RO' + K + m.ssrc, timestamp: now, type: 'remote-outbound-rtp', ssrc: m.ssrc, kind: m.kind,
        transportId: 'T01', codecId, packetsSent: m.remote.packetsSent, bytesSent: m.remote.bytesSent,
        localId: id, remoteTimestamp: m.remote.remoteTimestamp, reportsSent: m.remote.reportsSent,
        roundTripTimeMeasurements: 0, totalRoundTripTime: 0,
      }]);
    }
  }

  // outbound-rtp, its codec, media-source and remote-inbound-rtp (Chrome's
  // ids and members).
  function outboundStats(s, m, now, entries) {
    if (!m.ssrc) return;
    const tr = s.transceivers.find((t) => t && t.__t.mid === m.mid);
    const video = m.kind === 'video';
    const K = video ? 'V' : 'A';
    const id = 'OT01' + K + m.ssrc;
    const codec = tr && m.payloadType !== null ? (tr.__t.negotiatedCodecs || []).find((c) => c.payloadType === m.payloadType) : null;
    const codecId = codec ? 'COT01_' + codec.payloadType + (codec.sdpFmtpLine ? '_' + codec.sdpFmtpLine : '') : undefined;
    if (codec) {
      const c = { id: codecId, timestamp: now, type: 'codec', transportId: 'T01', payloadType: codec.payloadType, mimeType: codec.mimeType, clockRate: codec.clockRate };
      if (codec.channels) c.channels = codec.channels;
      if (codec.sdpFmtpLine) c.sdpFmtpLine = codec.sdpFmtpLine;
      entries.push([codecId, c]);
    }
    const e = m.encode || {};
    const track = tr ? tr.sender.track : null;
    const sourceId = track ? 'S' + K + (tr.sender.__s.key) : undefined;
    const r = {
      id, timestamp: now, type: 'outbound-rtp', ssrc: m.ssrc, kind: m.kind, transportId: 'T01', codecId, mid: m.mid,
      packetsSent: m.packetsSent, bytesSent: m.bytesSent, headerBytesSent: m.headerBytesSent,
      retransmittedPacketsSent: 0, retransmittedBytesSent: 0, nackCount: m.nackCount,
      targetBitrate: e.targetBitrate || 0, totalPacketSendDelay: 0, active: e.active !== false,
      mediaSourceId: sourceId,
    };
    if (m.rtxSsrc) r.rtxSsrc = m.rtxSsrc;
    if (m.remote) r.remoteId = 'RI' + K + m.ssrc;
    if (e.encoderImplementation) r.encoderImplementation = e.encoderImplementation;
    if (video) {
      Object.assign(r, {
        framesEncoded: e.framesEncoded || 0, keyFramesEncoded: e.keyFramesEncoded || 0, framesSent: m.framesSent,
        hugeFramesSent: 0, totalEncodeTime: e.totalEncodeTime || 0, totalEncodedBytesTarget: 0,
        firCount: m.firCount, pliCount: m.pliCount, qualityLimitationReason: e.qualityLimitationReason || 'none',
        qualityLimitationDurations: { bandwidth: 0, cpu: 0, none: 0, other: 0 }, qualityLimitationResolutionChanges: 0,
        powerEfficientEncoder: false, scalabilityMode: 'L1T1',
      });
      if (e.frameWidth) { r.frameWidth = e.frameWidth; r.frameHeight = e.frameHeight; r.framesPerSecond = e.framesPerSecond; }
    }
    entries.push([id, r]);
    if (track && sourceId && !entries.some((x) => x[0] === sourceId)) {
      const ms = { id: sourceId, timestamp: now, type: 'media-source', kind: m.kind, trackIdentifier: track.id };
      if (video) {
        ms.frames = e.sourceFrames || 0;
        if (e.sourceWidth) { ms.width = e.sourceWidth; ms.height = e.sourceHeight; ms.framesPerSecond = e.sourceFramesPerSecond; }
      } else {
        Object.assign(ms, { audioLevel: e.sourceAudioLevel || 0, totalAudioEnergy: e.sourceTotalAudioEnergy || 0, totalSamplesDuration: e.sourceTotalSamplesDuration || 0, echoReturnLoss: -100, echoReturnLossEnhancement: -100 });
      }
      entries.push([sourceId, ms]);
    }
    if (m.remote) {
      const ri = {
        id: 'RI' + K + m.ssrc, timestamp: now, type: 'remote-inbound-rtp', ssrc: m.ssrc, kind: m.kind, transportId: 'T01', codecId,
        jitter: m.remote.jitter, packetsLost: m.remote.packetsLost, localId: id, fractionLost: m.remote.fractionLost,
        roundTripTimeMeasurements: m.remote.roundTripTimeMeasurements, totalRoundTripTime: m.remote.totalRoundTripTime,
      };
      if (m.remote.roundTripTime !== null && m.remote.roundTripTime !== undefined) ri.roundTripTime = m.remote.roundTripTime;
      entries.push(['RI' + K + m.ssrc, ri]);
    }
  }

  // ------------------------------------------------------------- events from the transport

  N.hook(function (kind, id, payload, data) {
    const p = JSON.parse(payload);
    if (kind === 'captureended') { N.onCaptureEnded(p.source); return; }
    if (kind === 'devicechange') { N.onDevicesChanged(); return; }
    if (kind === 'certificate') {
      const w = CERT_WAIT.get(id);
      if (!w) return;
      CERT_WAIT.delete(id);
      if (p.fingerprint) w.resolve(new RTCCertificate(TOKEN, id, p.fingerprint, p.expires || Date.now() + 30 * 86400000));
      else w.reject(fail("Failed to execute 'generateCertificate' on 'RTCPeerConnection': Failed to generate certificate.", 'UnknownError'));
      return;
    }
    const pc = BY_ID.get(id);
    if (!pc) return;
    const s = PCS.get(pc);
    if (kind === 'stats') {
      const w = s.statsWaiters.get(p.request);
      if (w) { s.statsWaiters.delete(p.request); w(buildStats(pc, p)); }
      return;
    }
    if (s.closed) return;
    switch (kind) {
      case 'created': {
        s.ready = true;
        for (const w of s.readyWaiters.splice(0)) w();
        break;
      }
      case 'candidate': {
        const c = new RTCIceCandidate(p);
        s.localCandidates.push(c);
        s.desc = JSON.parse(N.state(s.id));
        fire(pc, new RTCPeerConnectionIceEvent('icecandidate', { candidate: c }));
        break;
      }
      case 'candidateerror':
        fire(pc, new RTCPeerConnectionIceErrorEvent('icecandidateerror', { url: p.url, errorCode: p.errorCode, errorText: p.errorText, address: null, port: null }));
        break;
      case 'gathered':
        gathered(pc);
        break;
      case 'ice':
        s.controlling = s.desc && s.desc.currentLocal && s.desc.currentLocal.type === 'offer';
        setIce(pc, p.state);
        break;
      case 'connected':
        s.dtls = 'connected';
        fire(s.dtlsTransport, new Event('statechange'));
        if (s.sctp) fire(s.sctp, new Event('statechange'));
        updateConnection(pc);
        break;
      case 'channelopen': {
        let dc = s.channels.get(p.channel);
        if (!dc) {
          dc = new RTCDataChannel(TOKEN, pc, {
            channel: p.channel, label: p.label, protocol: p.protocol, ordered: p.ordered,
            maxPacketLifeTime: p.maxPacketLifeTime, maxRetransmits: p.maxRetransmits, negotiated: p.negotiated, id: p.id,
          });
          s.channels.set(p.channel, dc);
          DCS.get(dc).readyState = 'open';
          fire(pc, new RTCDataChannelEvent('datachannel', { channel: dc }));
          // The page may close it in the datachannel handler.
          if (DCS.get(dc).readyState === 'open') fire(dc, new Event('open'));
          break;
        }
        const d = DCS.get(dc);
        d.id = p.id;
        if (d.readyState === 'connecting') { d.readyState = 'open'; fire(dc, new Event('open')); }
        break;
      }
      case 'message': {
        const dc = s.channels.get(p.channel);
        N.ack(s.id, p.bytes);
        if (!dc) break;
        const d = DCS.get(dc);
        if (d.readyState !== 'open') break;
        d.messagesReceived = (d.messagesReceived || 0) + 1;
        d.bytesReceived = (d.bytesReceived || 0) + p.bytes;
        let value = data;
        if (typeof data !== 'string' && d.binaryType === 'blob' && typeof Blob === 'function') value = new Blob([data]);
        fire(dc, new MessageEvent('message', { data: value }));
        break;
      }
      case 'sent': {
        const dc = s.channels.get(p.channel);
        if (!dc) break;
        const d = DCS.get(dc);
        const before = d.buffered;
        d.buffered = Math.max(0, d.buffered - p.bytes);
        d.messagesSent = (d.messagesSent || 0) + 1;
        d.bytesSent = (d.bytesSent || 0) + p.bytes;
        if (before > d.threshold && d.buffered <= d.threshold) fire(dc, new Event('bufferedamountlow'));
        break;
      }
      case 'channelclosed': {
        const dc = s.channels.get(p.channel);
        if (!dc) break;
        const d = DCS.get(dc);
        if (d.readyState === 'open') { d.readyState = 'closing'; fire(dc, new Event('closing')); }
        closeChannel(dc, false);
        break;
      }
      case 'receiver': {
        // The transport named the section: elements playing its track
        // can subscribe now.
        const tr = s.transceivers.find((t) => t && t.__t.mid === p.mid);
        if (tr) notifyTrack(tr.receiver.track);
        break;
      }
      case 'sender': {
        // The transport named a sending section: its sender can publish.
        const tr = s.transceivers.find((t) => t && t.__t.mid === p.mid);
        if (tr) { tr.sender.__s.token = true; syncSender(tr.sender); }
        break;
      }
      case 'flowing': {
        const tr = s.transceivers.find((t) => t && t.__t.mid === p.mid);
        if (tr) setMuted(tr.receiver.track, false);
        break;
      }
      case 'closed': {
        // The transport failed (or the network service went away).
        s.dtls = s.dtls === 'connected' ? 'closed' : 'failed';
        setIce(pc, 'failed');
        updateConnection(pc);
        for (const dc of s.channels.values()) closeChannel(dc, true);
        break;
      }
      default:
        break;
    }
  });

  global('RTCPeerConnection', RTCPeerConnection);
  global('webkitRTCPeerConnection', RTCPeerConnection);
  global('RTCSessionDescription', RTCSessionDescription);
  global('RTCIceCandidate', RTCIceCandidate);
  global('RTCDataChannel', RTCDataChannel);
  global('RTCDataChannelEvent', RTCDataChannelEvent);
  global('RTCPeerConnectionIceEvent', RTCPeerConnectionIceEvent);
  global('RTCPeerConnectionIceErrorEvent', RTCPeerConnectionIceErrorEvent);
  global('RTCTrackEvent', RTCTrackEvent);
  global('RTCError', RTCError);
  global('RTCErrorEvent', RTCErrorEvent);
  global('RTCRtpSender', RTCRtpSender);
  global('RTCRtpReceiver', RTCRtpReceiver);
  global('RTCRtpTransceiver', RTCRtpTransceiver);
  global('RTCDtlsTransport', RTCDtlsTransport);
  global('RTCIceTransport', RTCIceTransport);
  global('RTCSctpTransport', RTCSctpTransport);
  global('RTCCertificate', RTCCertificate);
  global('RTCStatsReport', RTCStatsReport);
  global('RTCDTMFSender', RTCDTMFSender);
})
