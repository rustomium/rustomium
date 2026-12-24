// Speech synthesis (https://webaudio.github.io/web-speech-api/#tts-section):
// window.speechSynthesis with the voices of the operating system. Each
// document keeps its queue here and gives the browser one utterance at a
// time (speech.rs). Loaded at the first use.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const data = new WeakMap();
  const of = (o, C) => {
    const s = data.get(o);
    if (!s || !(o instanceof C)) throw new TypeError('Illegal invocation');
    return s;
  };
  const define = (o, d) => Object.defineProperties(o, Object.fromEntries(
    Object.entries(Object.getOwnPropertyDescriptors(d)).map(([k, v]) => [k, Object.assign(v, { enumerable: true })])));
  const expose = (name, C) => {
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(G, name, { value: C, writable: true, configurable: true, enumerable: false });
  };
  const handlers = (P, types) => {
    for (const type of types) {
      const slot = new WeakMap();
      define(P, {
        get ['on' + type]() { return slot.has(this) ? slot.get(this).f : null; },
        set ['on' + type](f) {
          const old = slot.get(this);
          if (old) this.removeEventListener(type, old.l);
          slot.delete(this);
          if (typeof f !== 'function' && (f === null || typeof f !== 'object')) return;
          const l = function (e) { return typeof f === 'function' ? f.call(this, e) : undefined; };
          slot.set(this, { f, l });
          this.addEventListener(type, l);
        },
      });
    }
  };
  // (WebIDL `float`.)
  const float = (v) => {
    const n = Math.fround(Number(v));
    if (!Number.isFinite(n)) throw new TypeError('The provided float value is non-finite.');
    return n;
  };
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

  // ------------------------------------------------------------ voices
  class SpeechSynthesisVoice {
    constructor(token, v) {
      if (token !== TOKEN) illegal();
      data.set(this, v);
    }
  }
  for (const k of ['voiceURI', 'name', 'lang', 'localService', 'default']) {
    define(SpeechSynthesisVoice.prototype, { get [k]() { return of(this, SpeechSynthesisVoice)[k]; } });
  }
  expose('SpeechSynthesisVoice', SpeechSynthesisVoice);

  // ------------------------------------------------------------ utterances
  class SpeechSynthesisUtterance extends EventTarget {
    constructor(text) {
      super();
      data.set(this, { text: text === undefined ? '' : String(text), lang: '', voice: null, volume: 1, rate: 1, pitch: 1 });
    }
  }
  const U = SpeechSynthesisUtterance;
  define(U.prototype, {
    get text() { return of(this, U).text; },
    set text(v) { of(this, U).text = String(v); },
    get lang() { return of(this, U).lang; },
    set lang(v) { of(this, U).lang = String(v); },
    get voice() { return of(this, U).voice; },
    set voice(v) {
      if (v !== null && v !== undefined && !(v instanceof SpeechSynthesisVoice)) {
        throw new TypeError("Failed to set the 'voice' property on 'SpeechSynthesisUtterance': Failed to convert value to 'SpeechSynthesisVoice'.");
      }
      of(this, U).voice = v || null;
    },
    get volume() { return of(this, U).volume; },
    set volume(v) { of(this, U).volume = clamp(float(v), 0, 1); },
    get rate() { return of(this, U).rate; },
    set rate(v) { of(this, U).rate = clamp(float(v), Math.fround(0.1), 10); },
    get pitch() { return of(this, U).pitch; },
    set pitch(v) { of(this, U).pitch = clamp(float(v), 0, 2); },
  });
  handlers(U.prototype, ['start', 'end', 'error', 'pause', 'resume', 'mark', 'boundary']);
  expose('SpeechSynthesisUtterance', U);

  // ------------------------------------------------------------ events
  const ulong = (v) => (v === undefined ? 0 : Number(v) >>> 0);
  class SpeechSynthesisEvent extends Event {
    constructor(type, init) {
      const name = new.target === SpeechSynthesisErrorEvent ? 'SpeechSynthesisErrorEvent' : 'SpeechSynthesisEvent';
      if (arguments.length < 2) throw new TypeError(`Failed to construct '${name}': 2 arguments required, but only ${arguments.length} present.`);
      init = init === null || init === undefined ? {} : init;
      const { utterance } = init;
      if (!(utterance instanceof U)) throw new TypeError(`Failed to construct '${name}': Failed to read the 'utterance' property from 'SpeechSynthesisEventInit'.`);
      super(type, init);
      data.set(this, {
        utterance, charIndex: ulong(init.charIndex), charLength: ulong(init.charLength),
        elapsedTime: init.elapsedTime === undefined ? 0 : float(init.elapsedTime),
        name: init.name === undefined ? '' : String(init.name),
      });
    }
  }
  for (const k of ['utterance', 'charIndex', 'charLength', 'elapsedTime', 'name']) {
    define(SpeechSynthesisEvent.prototype, { get [k]() { return of(this, SpeechSynthesisEvent)[k]; } });
  }
  expose('SpeechSynthesisEvent', SpeechSynthesisEvent);
  const ERRORS = ['canceled', 'interrupted', 'audio-busy', 'audio-hardware', 'network', 'synthesis-unavailable', 'synthesis-failed',
    'language-unavailable', 'voice-unavailable', 'text-too-long', 'invalid-argument', 'not-allowed'];
  class SpeechSynthesisErrorEvent extends SpeechSynthesisEvent {
    constructor(type, init) {
      super(...arguments);
      const error = String(init.error);
      if (!ERRORS.includes(error)) throw new TypeError(`Failed to construct 'SpeechSynthesisErrorEvent': The provided value '${error}' is not a valid enum value of type SpeechSynthesisErrorCode.`);
      data.get(this).error = error;
    }
  }
  define(SpeechSynthesisErrorEvent.prototype, { get error() { return of(this, SpeechSynthesisErrorEvent).error; } });
  expose('SpeechSynthesisErrorEvent', SpeechSynthesisErrorEvent);

  // ------------------------------------------------------------ speechSynthesis
  const MAX_TEXT = 32767;
  let voices = [];
  let asked = false;
  const queue = [];
  let current = null; // { utterance, id, begun }
  let paused = false;
  let nextId = 1;
  const askVoices = () => {
    if (asked) return;
    asked = true;
    N.speech('voices');
  };
  const fire = (utterance, type, init) => utterance.dispatchEvent(new SpeechSynthesisEvent(type, Object.assign({ utterance }, init)));
  const fail = (utterance, error, elapsedTime) => utterance.dispatchEvent(new SpeechSynthesisErrorEvent('error', { utterance, error, elapsedTime }));
  const next = () => {
    while (!current && !paused && queue.length > 0) {
      const utterance = queue.shift();
      const u = data.get(utterance);
      if (!N.sticky()) { later(() => fail(utterance, 'not-allowed', 0)); continue; }
      if (u.text.length > MAX_TEXT) { later(() => fail(utterance, 'text-too-long', 0)); continue; }
      current = { utterance, id: nextId++ };
      const lang = u.lang || (G.document.documentElement && G.document.documentElement.lang) || '';
      N.speech('speak', current.id, u.text, lang, u.voice ? data.get(u.voice).voiceURI : '', u.volume, u.rate, u.pitch);
    }
  };
  const later = (f) => G.setTimeout(f, 0);
  class SpeechSynthesis extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) illegal();
      super();
      data.set(this, {});
    }
  }
  const S = SpeechSynthesis;
  define(S.prototype, {
    get pending() { of(this, S); return queue.length > 0; },
    get speaking() { of(this, S); return current !== null; },
    get paused() { of(this, S); return paused; },
    speak(utterance) {
      of(this, S);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'speak' on 'SpeechSynthesis': 1 argument required, but only 0 present.");
      if (!(utterance instanceof U)) throw new TypeError("Failed to execute 'speak' on 'SpeechSynthesis': parameter 1 is not of type 'SpeechSynthesisUtterance'.");
      queue.push(utterance);
      next();
    },
    cancel() {
      of(this, S);
      const [was, waiting] = [current, queue.splice(0)];
      current = null;
      if (was) N.speech('cancel', was.id);
      if (was || waiting.length > 0) {
        later(() => {
          if (was) fail(was.utterance, 'interrupted', 0);
          for (const u of waiting) fail(u, 'canceled', 0);
        });
      }
    },
    pause() {
      of(this, S);
      if (paused) return;
      paused = true;
      if (current) N.speech('pause', current.id);
    },
    resume() {
      of(this, S);
      if (!paused) return;
      paused = false;
      if (current) N.speech('resume', current.id);
      next();
    },
    getVoices() {
      of(this, S);
      askVoices();
      return voices.slice();
    },
  });
  handlers(S.prototype, ['voiceschanged']);
  expose('SpeechSynthesis', S);
  const synthesis = new S(TOKEN);
  const { speechSynthesis } = Object.getOwnPropertyDescriptors({ get speechSynthesis() { return synthesis; } });
  Object.defineProperty(G, 'speechSynthesis', Object.assign(speechSynthesis, { enumerable: true, configurable: true }));

  // From the browser: (what, id, ...).
  N.registerHook('speech', (what, id, a, b, c) => {
    if (what === 'voices') {
      voices = JSON.parse(id).map((v) => new SpeechSynthesisVoice(TOKEN, { voiceURI: v.uri, name: v.name, lang: v.lang, localService: true, default: v.default }));
      synthesis.dispatchEvent(new Event('voiceschanged'));
      return;
    }
    if (!current || current.id !== id) return;
    const { utterance } = current;
    const done = () => { current = null; };
    switch (what) {
      case 'start': case 'pause': case 'resume':
        fire(utterance, what, { elapsedTime: a, charIndex: b });
        break;
      case 'boundary': fire(utterance, 'boundary', { elapsedTime: a, charIndex: b, charLength: c, name: 'word' }); break;
      case 'end': done(); fire(utterance, 'end', { elapsedTime: a, charIndex: data.get(utterance).text.length }); break;
      default: done(); fail(utterance, what, a);
    }
    next();
  });
  askVoices();
})
