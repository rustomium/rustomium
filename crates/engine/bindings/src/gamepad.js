// Gamepad (https://w3c.github.io/gamepad/): navigator.getGamepads(), the
// Gamepad, GamepadButton, GamepadHapticActuator and GamepadEvent
// interfaces, and the gamepadconnected / gamepaddisconnected events.
//
// The browser reads the pads (XInput and Windows.Gaming.Input on Windows,
// evdev on Linux) and sends the focused page a snapshot of the pads that
// had a user gesture (a pressed button or a moved stick) whenever one
// changes; the `gamepads` hook below gets it. Pads are exposed to secure
// contexts only, and only while the `gamepad` permissions policy feature
// (default allowlist `*`) allows the document.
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
  const global = (name, K) => Object.defineProperty(G, name, { value: K, writable: true, configurable: true, enumerable: false });
  const EFFECTS = ['dual-rumble', 'trigger-rumble'];

  // ------------------------------------------------------------ GamepadButton
  const B = new WeakMap();
  class GamepadButton {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  accessor(GamepadButton.prototype, 'pressed', function () { return brand(B, this).pressed; });
  accessor(GamepadButton.prototype, 'touched', function () { return brand(B, this).touched; });
  accessor(GamepadButton.prototype, 'value', function () { return brand(B, this).value; });
  tag(GamepadButton, 'GamepadButton');
  const newButton = (pressed, touched, value) => {
    const b = new GamepadButton(TOKEN);
    B.set(b, { pressed, touched, value });
    return b;
  };

  // ------------------------------------------------------------ GamepadHapticActuator
  const H = new WeakMap();
  class GamepadHapticActuator {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  accessor(GamepadHapticActuator.prototype, 'effects', function () { return brand(H, this).effects; });
  // https://w3c.github.io/gamepad/#dom-gamepadhapticactuator-playeffect
  method(GamepadHapticActuator.prototype, 'playEffect', function playEffect(type, params) {
    let h;
    try {
      h = brand(H, this);
      const t = `${type}`;
      if (!EFFECTS.includes(t)) {
        throw new TypeError(`Failed to execute 'playEffect' on 'GamepadHapticActuator': The provided value '${t}' is not a valid enum value of type GamepadHapticEffectType.`);
      }
      if (params !== undefined && params !== null && typeof params !== 'object' && typeof params !== 'function') {
        throw new TypeError("Failed to execute 'playEffect' on 'GamepadHapticActuator': The provided value is not of type 'GamepadEffectParameters'.");
      }
      const p = params || {};
      const num = (v, d) => (v === undefined ? d : Number(v));
      const ull = (v) => {
        const n = num(v, 0);
        if (!Number.isFinite(n)) throw new TypeError("Failed to execute 'playEffect' on 'GamepadHapticActuator': Value is not a finite number.");
        return Math.max(0, Math.trunc(n));
      };
      const dbl = (v) => {
        const n = num(v, 0);
        if (!Number.isFinite(n)) throw new TypeError("Failed to execute 'playEffect' on 'GamepadHapticActuator': The provided double value is non-finite.");
        return n;
      };
      // Dictionary members in lexicographic order.
      const duration = ull(p.duration);
      const leftTrigger = dbl(p.leftTrigger);
      const rightTrigger = dbl(p.rightTrigger);
      const startDelay = ull(p.startDelay);
      const strongMagnitude = dbl(p.strongMagnitude);
      const weakMagnitude = dbl(p.weakMagnitude);
      // "Valid effect": magnitudes in [0, 1], duration + delay at most 5 s.
      const unit = (x) => x >= 0 && x <= 1;
      if (!unit(strongMagnitude) || !unit(weakMagnitude) || !unit(leftTrigger) || !unit(rightTrigger)
          || duration + startDelay > 5000) {
        throw new TypeError("Failed to execute 'playEffect' on 'GamepadHapticActuator': Invalid gamepad haptic effect parameters.");
      }
      if (!h.effects.includes(t)) {
        throw new DOMException("Failed to execute 'playEffect' on 'GamepadHapticActuator': The effect type is not supported by this gamepad.", 'NotSupportedError');
      }
      const doc = G.document;
      if (!N.fullyActive() || !doc || doc.visibilityState !== 'visible') {
        throw new DOMException("Failed to execute 'playEffect' on 'GamepadHapticActuator': The document is not active or not visible.", 'InvalidStateError');
      }
      return play(h, t, { duration, startDelay, strongMagnitude, weakMagnitude, leftTrigger, rightTrigger });
    } catch (e) {
      return Promise.reject(e);
    }
  }, 1);
  // https://w3c.github.io/gamepad/#dom-gamepadhapticactuator-reset
  method(GamepadHapticActuator.prototype, 'reset', function reset() {
    let h;
    try {
      h = brand(H, this);
      if (!N.fullyActive()) {
        throw new DOMException("Failed to execute 'reset' on 'GamepadHapticActuator': The document is not active.", 'InvalidStateError');
      }
    } catch (e) {
      return Promise.reject(e);
    }
    return new Promise((resolve) => {
      if (h.playing) {
        const p = h.playing;
        h.playing = null;
        clearTimeout(p.timer);
        p.resolve('preempted');
        N.effect(h.index, 'dual-rumble', 0, 0, 0, 0, 0, 0);
      }
      resolve('complete');
    });
  }, 0);
  tag(GamepadHapticActuator, 'GamepadHapticActuator');

  // Plays an effect: a playing one is preempted; the promise settles
  // when the effect's time is over (the browser stops the motors).
  const play = (h, type, p) => new Promise((resolve) => {
    if (h.playing) {
      const old = h.playing;
      h.playing = null;
      clearTimeout(old.timer);
      old.resolve('preempted');
    }
    const entry = { resolve, timer: 0 };
    h.playing = entry;
    N.effect(h.index, type, p.strongMagnitude, p.weakMagnitude, p.leftTrigger, p.rightTrigger, p.duration, p.startDelay);
    entry.timer = setTimeout(() => {
      if (h.playing === entry) h.playing = null;
      resolve('complete');
    }, p.duration + p.startDelay);
  });

  // ------------------------------------------------------------ Gamepad
  const P = new WeakMap();
  class Gamepad {
    constructor(token) { if (token !== TOKEN) illegal(); }
  }
  accessor(Gamepad.prototype, 'id', function () { return brand(P, this).id; });
  accessor(Gamepad.prototype, 'index', function () { return brand(P, this).index; });
  accessor(Gamepad.prototype, 'connected', function () { return brand(P, this).connected; });
  accessor(Gamepad.prototype, 'timestamp', function () { return brand(P, this).timestamp; });
  accessor(Gamepad.prototype, 'mapping', function () { return brand(P, this).mapping; });
  accessor(Gamepad.prototype, 'axes', function () { return brand(P, this).axes; });
  accessor(Gamepad.prototype, 'buttons', function () { return brand(P, this).buttons; });
  accessor(Gamepad.prototype, 'touches', function () { return brand(P, this).touches; });
  accessor(Gamepad.prototype, 'vibrationActuator', function () { return brand(P, this).actuator; });
  tag(Gamepad, 'Gamepad');

  // ------------------------------------------------------------ GamepadEvent
  const E = new WeakMap();
  class GamepadEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) {
        throw new TypeError("Failed to construct 'GamepadEvent': 1 argument required, but only 0 present.");
      }
      if (init !== undefined && init !== null && typeof init !== 'object' && typeof init !== 'function') {
        throw new TypeError("Failed to construct 'GamepadEvent': The provided value is not of type 'GamepadEventInit'.");
      }
      const gp = init ? init.gamepad : undefined;
      if (gp !== undefined && gp !== null && !P.has(gp)) {
        throw new TypeError("Failed to construct 'GamepadEvent': Failed to read the 'gamepad' property from 'GamepadEventInit': Failed to convert value to 'Gamepad'.");
      }
      super(type, init);
      E.set(this, gp === undefined ? null : gp);
    }
  }
  accessor(GamepadEvent.prototype, 'gamepad', function () {
    if (!E.has(this)) throw new TypeError('Illegal invocation');
    return E.get(this);
  });
  tag(GamepadEvent, 'GamepadEvent');

  // ------------------------------------------------------------ the pads
  // This document's [[gamepads]]: index -> Gamepad (exposed pads only).
  const pads = [];
  let watching = false;
  const watch = () => {
    if (!watching) {
      watching = true;
      N.watch();
    }
  };
  // Exposure: a secure context whose document the policy allows.
  const exposed = () => G.isSecureContext === true && G.document && N.policyAllowed(G.document, 'gamepad');

  const frozen = (a) => Object.freeze(a);
  const sameButtons = (a, b) => a.length === b.length && a.every((x, i) => {
    const s = B.get(x);
    return s.pressed === b[i][0] && s.touched === b[i][1] && s.value === b[i][2];
  });
  const sameAxes = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

  // "Update gamepad state" from a snapshot entry.
  const update = (g, d, now) => {
    const s = P.get(g);
    s.id = d.id;
    s.mapping = d.mapping === 'standard' ? 'standard' : '';
    if (!sameAxes(s.axes, d.axes) || !sameButtons(s.buttons, d.buttons)) {
      s.axes = frozen(d.axes.slice());
      s.buttons = frozen(d.buttons.map((b) => newButton(!!b[0], !!b[1], +b[2])));
      s.timestamp = now;
    }
    H.get(s.actuator).effects = frozen(d.effects.slice());
  };

  const newPad = (d, now) => {
    const g = new Gamepad(TOKEN);
    const actuator = new GamepadHapticActuator(TOKEN);
    H.set(actuator, { index: d.index, effects: frozen([]), playing: null });
    P.set(g, {
      id: '', index: d.index, connected: true, timestamp: now, mapping: '',
      axes: frozen([]), buttons: frozen([]), touches: frozen([]), actuator,
    });
    update(g, d, now);
    P.get(g).timestamp = now;
    return g;
  };

  const fire = (type, g) => {
    const e = new GamepadEvent(type, { gamepad: g });
    N.trusted(e);
    N.dispatch(G, e);
  };

  // The browser's snapshot (an array of pads with a user gesture).
  N.hook('gamepads', function gamepads(json) {
    if (!exposed() || !N.fullyActive()) return;
    let list;
    try {
      list = JSON.parse(json);
    } catch (e) {
      return;
    }
    const now = performance.now();
    const seen = new Set();
    const connected = [];
    for (const d of list) {
      if (!d || typeof d.index !== 'number') continue;
      seen.add(d.index);
      const g = pads[d.index];
      if (g && P.get(g).id === d.id) {
        update(g, d, now);
      } else {
        if (g) {
          P.get(g).connected = false;
          pads[d.index] = undefined;
          fire('gamepaddisconnected', g);
        }
        const n = newPad(d, now);
        pads[d.index] = n;
        connected.push(n);
      }
    }
    for (let i = 0; i < pads.length; i++) {
      const g = pads[i];
      if (g && !seen.has(i)) {
        P.get(g).connected = false;
        pads[i] = undefined;
        const h = H.get(P.get(g).actuator);
        if (h.playing) {
          clearTimeout(h.playing.timer);
          h.playing.resolve('preempted');
          h.playing = null;
        }
        fire('gamepaddisconnected', g);
      }
    }
    while (pads.length && pads[pads.length - 1] === undefined) pads.length--;
    for (const g of connected) fire('gamepadconnected', g);
  });

  // https://w3c.github.io/gamepad/#dom-navigator-getgamepads
  method(G.Navigator.prototype, 'getGamepads', function getGamepads() {
    if (!(this instanceof G.Navigator)) throw new TypeError('Illegal invocation');
    const doc = G.document;
    if (!N.fullyActive() || !doc) return [];
    if (!N.policyAllowed(doc, 'gamepad')) {
      throw new DOMException("Failed to execute 'getGamepads' on 'Navigator': Access to the feature \"gamepad\" is disallowed by permissions policy.", 'SecurityError');
    }
    if (G.isSecureContext !== true) return [];
    watch();
    const out = [];
    for (let i = 0; i < pads.length; i++) out.push(pads[i] || null);
    return out;
  }, 0);

  // ongamepadconnected / ongamepaddisconnected (WindowEventHandlers: on
  // the window, and on <body> / <frameset> forwarding to it).
  const handlers = {};
  for (const n of ['gamepadconnected', 'gamepaddisconnected']) {
    const get = function () { return handlers[n] === undefined ? null : handlers[n]; };
    const set = function (v) {
      if (!(n in handlers)) {
        G.addEventListener(n, function (e) {
          const f = handlers[n];
          if (typeof f === 'function' && f.call(G, e) === false) e.preventDefault();
        });
      }
      handlers[n] = typeof v === 'function' || (typeof v === 'object' && v !== null) ? v : null;
      if (handlers[n]) watch();
    };
    const protos = [G.Window && G.Window.prototype, G.HTMLBodyElement && G.HTMLBodyElement.prototype,
      G.HTMLFrameSetElement && G.HTMLFrameSetElement.prototype];
    for (const proto of protos) if (proto) accessor(proto, 'on' + n, get, set);
  }
  // A listener for the events starts reading the pads (see events.rs).
  N.hook('gamepadListener', function gamepadListener() {
    if (exposed()) watch();
  });

  for (const [name, K] of [['Gamepad', Gamepad], ['GamepadButton', GamepadButton],
    ['GamepadHapticActuator', GamepadHapticActuator], ['GamepadEvent', GamepadEvent]]) {
    global(name, K);
  }
})
