// Media Session (https://w3c.github.io/mediasession/): navigator.mediaSession,
// MediaMetadata and ChapterInformation. The state of the top-level
// document's session (metadata, playback state, position, the actions it
// handles) goes to the embedder (N.update), which shows it in the OS media
// overlay and sends back the OS media keys and overlay buttons as actions
// (the `action` hook).
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Navigator) return;
  const TOKEN = {};
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  const brand = (map, o) => {
    const s = map.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const accessor = (proto, name, get, set) => {
    const d = { configurable: true, enumerable: true, get };
    if (set) d.set = set;
    Object.defineProperty(proto, name, d);
  };
  const method = (proto, name, fn, length) => {
    Object.defineProperty(proto, name, { value: fn, writable: true, configurable: true, enumerable: true });
    Object.defineProperty(fn, 'length', { value: length });
    Object.defineProperty(fn, 'name', { value: name });
  };
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const dict = (v, what) => {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') throw new TypeError(`${what} is not an object.`);
    return v;
  };
  const sequence = (v, what) => {
    if (v === undefined) return [];
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError(`${what} is not iterable.`);
    }
    return Array.from(v);
  };

  // "Convert artwork algorithm": a frozen array of frozen plain objects
  // with parsed URLs (resolved against the entry settings object's base
  // URL: the realm calling in).
  const convertArtwork = (input, what) => {
    const out = [];
    for (const raw of sequence(input, what)) {
      const img = dict(raw, 'MediaImage');
      // Members in lexicographic order: sizes, src (required), type.
      const sizes = img.sizes === undefined ? '' : `${img.sizes}`;
      if (img.src === undefined) throw new TypeError("Failed to read the 'src' property from 'MediaImage': Required member is undefined.");
      const src = `${img.src}`;
      const type = img.type === undefined ? '' : `${img.type}`;
      let href;
      try {
        href = new URL(src, N.baseUrl()).href;
      } catch (e) {
        throw new TypeError(`Failed to convert artwork: '${src}' is not a valid URL.`);
      }
      out.push(Object.freeze({ src: href, sizes, type }));
    }
    return Object.freeze(out);
  };

  // ------------------------------------------------------------ ChapterInformation
  const C = new WeakMap();
  class ChapterInformation {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  accessor(ChapterInformation.prototype, 'title', function () { return brand(C, this).title; });
  accessor(ChapterInformation.prototype, 'startTime', function () { return brand(C, this).startTime; });
  accessor(ChapterInformation.prototype, 'artwork', function () { return brand(C, this).artwork; });
  tag(ChapterInformation, 'ChapterInformation');
  const makeChapter = (raw) => {
    const init = dict(raw, 'ChapterInformationInit');
    const artwork = convertArtwork(init.artwork, "Failed to read the 'artwork' property from 'ChapterInformationInit'");
    const startTime = init.startTime === undefined ? 0 : Number(init.startTime);
    if (!Number.isFinite(startTime)) throw new TypeError("Failed to read the 'startTime' property from 'ChapterInformationInit': The provided double value is non-finite.");
    const title = init.title === undefined ? '' : `${init.title}`;
    const c = new ChapterInformation(TOKEN);
    C.set(c, { title, startTime, artwork });
    return Object.freeze(c);
  };

  // ------------------------------------------------------------ MediaMetadata
  const M = new WeakMap();
  // The session whose metadata each MediaMetadata is (changes update it).
  const owners = new WeakMap();
  const changed = (m) => {
    const s = owners.get(m);
    if (s) report(s);
  };
  class MediaMetadata {
    constructor(init) {
      if (!new.target) throw new TypeError("Failed to construct 'MediaMetadata': Please use the 'new' operator.");
      const d = dict(init, "Failed to construct 'MediaMetadata': The provided value");
      // Members in lexicographic order.
      const album = d.album === undefined ? '' : `${d.album}`;
      const artist = d.artist === undefined ? '' : `${d.artist}`;
      const artwork = convertArtwork(d.artwork, "Failed to read the 'artwork' property from 'MediaMetadataInit'");
      const chapters = sequence(d.chapterInfo, "Failed to read the 'chapterInfo' property from 'MediaMetadataInit'");
      const chapterInfo = Object.freeze(chapters.map(makeChapter));
      const title = d.title === undefined ? '' : `${d.title}`;
      M.set(this, { title, artist, album, artwork, chapterInfo });
    }
  }
  for (const k of ['title', 'artist', 'album']) {
    accessor(MediaMetadata.prototype, k, function () { return brand(M, this)[k]; }, function (v) {
      const s = brand(M, this);
      s[k] = `${v}`;
      changed(this);
    });
  }
  accessor(MediaMetadata.prototype, 'artwork', function () { return brand(M, this).artwork; }, function (v) {
    const s = brand(M, this);
    s.artwork = convertArtwork(v, "Failed to set the 'artwork' property on 'MediaMetadata'");
    changed(this);
  });
  accessor(MediaMetadata.prototype, 'chapterInfo', function () { return brand(M, this).chapterInfo; });
  tag(MediaMetadata, 'MediaMetadata');

  // ------------------------------------------------------------ MediaSession
  const ACTIONS = ['play', 'pause', 'seekbackward', 'seekforward', 'previoustrack', 'nexttrack', 'skipad', 'stop',
    'seekto', 'togglemicrophone', 'togglecamera', 'togglescreenshare', 'hangup', 'previousslide', 'nextslide',
    'enterpictureinpicture', 'voiceactivity'];
  const STATES = ['none', 'paused', 'playing'];
  const S = new WeakMap();
  let pendingReport = false;
  // The embedder sees the state at the end of the task (one update for
  // several changes).
  const report = (s) => {
    if (pendingReport) return;
    pendingReport = true;
    queueMicrotask(() => {
      pendingReport = false;
      const m = s.metadata ? M.get(s.metadata) : null;
      N.update(JSON.stringify({
        title: m ? m.title : null,
        artist: m ? m.artist : '',
        album: m ? m.album : '',
        artwork: m ? m.artwork.map((a) => [a.src, a.sizes, a.type]) : [],
        playbackState: actualState(s),
        // JSON turns an infinite duration into null.
        position: s.position ? [s.position.duration, s.position.playbackRate, currentPosition(s)] : null,
        actions: ACTIONS.filter((a) => s.handlers.has(a)),
      }));
    });
  };
  // "Actual playback state": the page's, or when it says `none`, the
  // guessed one from its media elements.
  const actualState = (s) => {
    if (s.playbackState !== 'none') return s.playbackState;
    if (!G.document) return 'none';
    let paused = false;
    for (const m of G.document.querySelectorAll('audio, video')) {
      if (!m.paused && !m.ended) return 'playing';
      if (m.currentTime > 0) paused = true;
    }
    return paused ? 'paused' : 'none';
  };
  class MediaSession {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  accessor(MediaSession.prototype, 'metadata', function () { return brand(S, this).metadata; }, function (v) {
    const s = brand(S, this);
    if (v !== null && v !== undefined && !M.has(v)) {
      throw new TypeError("Failed to set the 'metadata' property on 'MediaSession': The provided value is not of type 'MediaMetadata'.");
    }
    if (s.metadata) owners.delete(s.metadata);
    s.metadata = v === undefined ? null : v;
    if (s.metadata) owners.set(s.metadata, s);
    report(s);
  });
  accessor(MediaSession.prototype, 'playbackState', function () { return brand(S, this).playbackState; }, function (v) {
    const s = brand(S, this);
    const state = `${v}`;
    // An invalid enum value is ignored (WebIDL enumeration attribute).
    if (!STATES.includes(state)) return;
    s.playbackState = state;
    // The position advances only while playing: take a new snapshot.
    if (s.position) s.position = Object.assign({}, s.position, { position: currentPosition(s), updated: N.now() });
    report(s);
  });
  const currentPosition = (s) => {
    const p = s.position;
    if (!p) return 0;
    if (s.playbackState !== 'playing') return p.position;
    const t = p.position + ((N.now() - p.updated) / 1000) * p.playbackRate;
    return Math.max(0, Math.min(p.duration, t));
  };
  method(MediaSession.prototype, 'setActionHandler', function setActionHandler(action, handler) {
    const s = brand(S, this);
    if (arguments.length < 2) throw new TypeError(`Failed to execute 'setActionHandler' on 'MediaSession': 2 arguments required, but only ${arguments.length} present.`);
    const a = `${action}`;
    if (!ACTIONS.includes(a)) {
      throw new TypeError(`Failed to execute 'setActionHandler' on 'MediaSession': The provided value '${a}' is not a valid enum value of type MediaSessionAction.`);
    }
    if (handler !== null && handler !== undefined && typeof handler !== 'function') {
      throw new TypeError("Failed to execute 'setActionHandler' on 'MediaSession': The callback provided as parameter 2 is not a function.");
    }
    if (handler === null || handler === undefined) s.handlers.delete(a);
    else s.handlers.set(a, handler);
    report(s);
  }, 2);
  method(MediaSession.prototype, 'setPositionState', function setPositionState(state) {
    const s = brand(S, this);
    const d = dict(state, "Failed to execute 'setPositionState' on 'MediaSession': parameter 1");
    const PREFIX = "Failed to execute 'setPositionState' on 'MediaSession': ";
    // Members in lexicographic order: duration, playbackRate, position.
    const duration = d.duration === undefined ? undefined : Number(d.duration);
    const rate = d.playbackRate === undefined ? undefined : Number(d.playbackRate);
    if (rate !== undefined && !Number.isFinite(rate)) throw new TypeError(`${PREFIX}The provided double value is non-finite.`);
    const position = d.position === undefined ? undefined : Number(d.position);
    if (position !== undefined && !Number.isFinite(position)) throw new TypeError(`${PREFIX}The provided double value is non-finite.`);
    // An empty dictionary clears the position state.
    if (duration === undefined && rate === undefined && position === undefined) {
      s.position = null;
      report(s);
      return;
    }
    if (duration === undefined) throw new TypeError(`${PREFIX}The duration must be provided.`);
    if (Number.isNaN(duration) || duration < 0) throw new TypeError(`${PREFIX}The provided duration cannot be less than zero.`);
    const pos = position === undefined ? 0 : position;
    if (pos < 0) throw new TypeError(`${PREFIX}The provided position cannot be less than zero.`);
    if (pos > duration) throw new TypeError(`${PREFIX}The provided position cannot be greater than the duration.`);
    const playbackRate = rate === undefined ? 1 : rate;
    if (playbackRate === 0) throw new TypeError(`${PREFIX}The provided playbackRate cannot be equal to zero.`);
    s.position = { duration, playbackRate, position: pos, updated: N.now() };
    report(s);
  }, 0);
  for (const name of ['setMicrophoneActive', 'setCameraActive', 'setScreenshareActive']) {
    method(MediaSession.prototype, name, function (active) {
      try {
        const s = brand(S, this);
        if (arguments.length < 1) throw new TypeError(`Failed to execute '${name}' on 'MediaSession': 1 argument required, but only 0 present.`);
        s[name] = !!active;
        return Promise.resolve();
      } catch (e) {
        return Promise.reject(e);
      }
    }, 1);
  }
  tag(MediaSession, 'MediaSession');

  let session = null;
  const getSession = () => {
    if (session === null) {
      session = new MediaSession(TOKEN);
      S.set(session, { metadata: null, playbackState: 'none', position: null, handlers: new Map() });
    }
    return session;
  };
  accessor(G.Navigator.prototype, 'mediaSession', function mediaSession() { return getSession(); });
  // Media elements starting or stopping change the guessed state.
  for (const type of ['play', 'pause', 'ended', 'emptied']) {
    G.addEventListener(type, (e) => {
      if (G.HTMLMediaElement && e.target instanceof G.HTMLMediaElement) report(S.get(getSession()));
    }, true);
  }

  // An action from the OS (media keys, the overlay's buttons): the page's
  // handler, else the default behaviour for play/pause/stop on the
  // session's media elements.
  N.registerHook(function mediaSessionAction(action, seekOffset, seekTime, fastSeek) {
    const s = S.get(getSession());
    const handler = s.handlers.get(action);
    const details = { action };
    if (action === 'seekbackward' || action === 'seekforward') {
      if (seekOffset !== null && seekOffset !== undefined) details.seekOffset = seekOffset;
    }
    if (action === 'seekto') {
      details.seekTime = seekTime;
      if (fastSeek !== null && fastSeek !== undefined) details.fastSeek = !!fastSeek;
    }
    if (handler) {
      try {
        handler.call(getSession(), details);
      } catch (e) {
        N.report(e);
      }
      return;
    }
    // Default handling: play/pause the playing (or last paused) media.
    const media = G.document ? Array.from(G.document.querySelectorAll('audio, video')) : [];
    if (action === 'pause' || action === 'stop') {
      for (const m of media) if (!m.paused) m.pause();
    } else if (action === 'play') {
      const m = media.find((x) => x.paused && x.currentTime > 0) || media.find((x) => x.paused);
      if (m) m.play().catch(() => {});
    }
  });

  for (const [name, K] of [['MediaSession', MediaSession], ['MediaMetadata', MediaMetadata], ['ChapterInformation', ChapterInformation]]) {
    Object.defineProperty(G, name, { value: K, writable: true, configurable: true, enumerable: false });
  }
})
