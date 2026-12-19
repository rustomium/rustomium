// The runner's `/resources/testdriver-vendor.js` (see `wpt_serve::serve`).
//
// Computed roles and names come from the engine's accessibility code
// (`__rustomium_ax`, installed by the runner). User input
// (`test_driver.click()`, `send_keys()`, `action_sequence()`) is queued
// here as flat steps in viewport coordinates; the runner takes the queue
// between tasks (`__rustomium_input.take()`) and performs the steps through
// the engine's input path (hit testing, trusted pointer, mouse and keyboard
// events, focus, form controls and editing), then settles the promise
// (`__rustomium_input.done()`).
(function () {
  'use strict';
  const internal = window.test_driver_internal;
  internal.in_automation = true;
  if (window.__rustomium_ax) {
    const ax = window.__rustomium_ax;
    internal.get_computed_role = async (el) => ax.role(el);
    internal.get_computed_label = async (el) => ax.label(el);
    internal.get_computed_name = async (el) => ax.label(el);
  }
  // Only the top-level document's input is automated.
  if (window !== window.top) return;

  const queue = [];
  const waiting = new Map();
  let nextId = 1;
  Object.defineProperty(window, '__rustomium_input', {
    value: Object.freeze({
      take() {
        return queue.length ? JSON.stringify(queue.shift()) : '';
      },
      done(id, error, value) {
        const w = waiting.get(id);
        if (!w) return;
        waiting.delete(id);
        if (error) w.reject(new Error(error));
        else w.resolve(value);
      },
    }),
  });
  const perform = (steps) => new Promise((resolve, reject) => {
    const id = nextId++;
    waiting.set(id, { resolve, reject });
    queue.push({ id, steps });
  });

  // ---------------------------------------------------------------- keys

  // WebDriver's key codepoints (https://w3c.github.io/webdriver/#keyboard-actions):
  // [key, code, location].
  const SPECIAL = {
    '': ['Unidentified', '', 0], '': ['Cancel', '', 0], '': ['Help', 'Help', 0],
    '': ['Backspace', 'Backspace', 0], '': ['Tab', 'Tab', 0], '': ['Clear', '', 0],
    '': ['Enter', 'Enter', 0], '': ['Enter', 'NumpadEnter', 3],
    '': ['Shift', 'ShiftLeft', 1], '': ['Control', 'ControlLeft', 1],
    '': ['Alt', 'AltLeft', 1], '': ['Pause', 'Pause', 0], '': ['Escape', 'Escape', 0],
    '': [' ', 'Space', 0], '': ['PageUp', 'PageUp', 0], '': ['PageDown', 'PageDown', 0],
    '': ['End', 'End', 0], '': ['Home', 'Home', 0], '': ['ArrowLeft', 'ArrowLeft', 0],
    '': ['ArrowUp', 'ArrowUp', 0], '': ['ArrowRight', 'ArrowRight', 0],
    '': ['ArrowDown', 'ArrowDown', 0], '': ['Insert', 'Insert', 0],
    '': ['Delete', 'Delete', 0], '': [';', 'Semicolon', 0], '': ['=', 'Equal', 0],
    '': ['*', 'NumpadMultiply', 3], '': ['+', 'NumpadAdd', 3],
    '': [',', 'NumpadComma', 3], '': ['-', 'NumpadSubtract', 3],
    '': ['.', 'NumpadDecimal', 3], '': ['/', 'NumpadDivide', 3],
    '': ['Meta', 'MetaLeft', 1], '': ['ZenkakuHankaku', '', 0],
    '': ['Shift', 'ShiftRight', 2], '': ['Control', 'ControlRight', 2],
    '': ['Alt', 'AltRight', 2], '': ['Meta', 'MetaRight', 2],
    '': ['PageUp', 'Numpad9', 3], '': ['PageDown', 'Numpad3', 3],
    '': ['End', 'Numpad1', 3], '': ['Home', 'Numpad7', 3],
    '': ['ArrowLeft', 'Numpad4', 3], '': ['ArrowUp', 'Numpad8', 3],
    '': ['ArrowRight', 'Numpad6', 3], '': ['ArrowDown', 'Numpad2', 3],
    '': ['Insert', 'Numpad0', 3], '': ['Delete', 'NumpadDecimal', 3],
  };
  for (let i = 0; i < 10; i++) SPECIAL[String.fromCharCode(0xE01A + i)] = [String(i), `Numpad${i}`, 3];
  for (let i = 1; i <= 12; i++) SPECIAL[String.fromCharCode(0xE030 + i)] = [`F${i}`, `F${i}`, 0];
  // The US layout's codes of printable characters (unshifted, shifted).
  const PUNCT = {
    '`': 'Backquote', '~': 'Backquote', '-': 'Minus', '_': 'Minus', '=': 'Equal', '+': 'Equal',
    '[': 'BracketLeft', '{': 'BracketLeft', ']': 'BracketRight', '}': 'BracketRight',
    '\\': 'Backslash', '|': 'Backslash', ';': 'Semicolon', ':': 'Semicolon', "'": 'Quote',
    '"': 'Quote', ',': 'Comma', '<': 'Comma', '.': 'Period', '>': 'Period', '/': 'Slash',
    '?': 'Slash', ' ': 'Space', '\n': 'Enter', '\r': 'Enter', '\t': 'Tab',
  };
  const SHIFTED_DIGITS = ')!@#$%^&*(';
  const MODIFIERS = new Set(['Shift', 'Control', 'Alt', 'Meta']);
  // A key action's value: { key, code, location }.
  function keyInfo(value) {
    const s = String(value);
    if (SPECIAL[s]) {
      const [key, code, location] = SPECIAL[s];
      return { key, code, location };
    }
    let code = '';
    if (/^[a-z]$/i.test(s)) code = `Key${s.toUpperCase()}`;
    else if (/^[0-9]$/.test(s)) code = `Digit${s}`;
    else if (SHIFTED_DIGITS.includes(s)) code = `Digit${SHIFTED_DIGITS.indexOf(s)}`;
    else if (PUNCT[s]) code = PUNCT[s];
    if (s === '\n' || s === '\r') return { key: 'Enter', code: 'Enter', location: 0 };
    if (s === '\t') return { key: 'Tab', code: 'Tab', location: 0 };
    return { key: s, code, location: 0 };
  }
  const keyStep = (type, value) => Object.assign({ t: type }, keyInfo(value));

  // ---------------------------------------------------------------- pointer

  // The in-view centre of an element's first client rect (WebDriver).
  function centre(el) {
    const rects = el.getClientRects();
    if (!rects.length) throw new Error('element not interactable: no client rects');
    const r = rects[0];
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const left = Math.max(0, Math.min(r.left, r.right));
    const right = Math.min(vw, Math.max(r.left, r.right));
    const top = Math.max(0, Math.min(r.top, r.bottom));
    const bottom = Math.min(vh, Math.max(r.top, r.bottom));
    return [Math.floor((left + right) / 2), Math.floor((top + bottom) / 2)];
  }
  const sameWindow = (el) => !el || !el.ownerDocument || el.ownerDocument === document;

  internal.click = async function (element, coords) {
    if (!sameWindow(element)) throw new Error('click() in frames is not supported by this runner');
    const x = Math.floor(coords.x);
    const y = Math.floor(coords.y);
    return perform([
      { t: 'move', x, y, pointerType: 'mouse' },
      { t: 'down', button: 0, pointerType: 'mouse' },
      { t: 'up', button: 0, pointerType: 'mouse' },
    ]);
  };

  internal.send_keys = async function (element, keys) {
    if (!sameWindow(element)) throw new Error('send_keys() in frames is not supported by this runner');
    // Element Send Keys: focus the element (the caret at the end of a
    // text control's value) unless it has the focus.
    if (document.activeElement !== element) {
      element.focus();
      if (document.activeElement !== element && !element.isContentEditable) {
        throw new Error('element not interactable');
      }
      try {
        if (typeof element.setSelectionRange === 'function' && typeof element.value === 'string') {
          const n = element.value.length;
          element.setSelectionRange(n, n);
        }
      } catch (e) { /* types without a selection */ }
    }
    const steps = [];
    const held = [];
    for (const ch of String(keys)) {
      const info = keyInfo(ch);
      if (MODIFIERS.has(info.key)) {
        // Modifiers stay pressed until pressed again or the end.
        const i = held.findIndex((h) => h.key === info.key);
        if (i >= 0) {
          steps.push(Object.assign({ t: 'kup' }, held[i]));
          held.splice(i, 1);
        } else {
          steps.push(Object.assign({ t: 'kdown' }, info));
          held.push(info);
        }
        continue;
      }
      if (ch === '') {
        // NULL releases every held modifier.
        while (held.length) steps.push(Object.assign({ t: 'kup' }, held.pop()));
        continue;
      }
      steps.push(Object.assign({ t: 'kdown' }, info));
      steps.push(Object.assign({ t: 'kup' }, info));
    }
    while (held.length) steps.push(Object.assign({ t: 'kup' }, held.pop()));
    return perform(steps);
  };

  // Input sources keep their state across sequences (WebDriver's input
  // state): the pointer positions.
  const pointers = new Map();
  internal.action_sequence = async function (sources, context) {
    if (context && context !== window) throw new Error('action_sequence() in frames is not supported by this runner');
    const steps = [];
    const ticks = Math.max(0, ...sources.map((s) => (s.actions || []).length));
    for (let i = 0; i < ticks; i++) {
      let duration = 0;
      // Time already spent in this tick by interpolated pointer moves.
      let spent = 0;
      for (const source of sources) {
        const a = (source.actions || [])[i];
        if (!a) continue;
        if (typeof a.duration === 'number') duration = Math.max(duration, a.duration);
        const type = source.type;
        if (type === 'key') {
          if (a.type === 'keyDown') steps.push(keyStep('kdown', a.value));
          else if (a.type === 'keyUp') steps.push(keyStep('kup', a.value));
        } else if (type === 'pointer') {
          const pointerType = (source.parameters && source.parameters.pointerType) || 'mouse';
          const id = source.id || 'default';
          if (!pointers.has(id)) pointers.set(id, { x: 0, y: 0 });
          const p = pointers.get(id);
          if (a.type === 'pointerMove') {
            let x = Math.trunc(Number(a.x) || 0);
            let y = Math.trunc(Number(a.y) || 0);
            const origin = a.origin === undefined ? 'viewport' : a.origin;
            if (origin === 'pointer') {
              x += p.x;
              y += p.y;
            } else if (origin && typeof origin === 'object') {
              if (!sameWindow(origin)) throw new Error('pointer origins in frames are not supported by this runner');
              const [cx, cy] = centre(origin);
              x += cx;
              y += cy;
            }
            if (x < 0 || y < 0 || x > window.innerWidth || y > window.innerHeight) {
              throw new Error('move target out of bounds');
            }
            // A move with a duration passes through intermediate points,
            // one per animation frame.
            const d = typeof a.duration === 'number' ? a.duration : 0;
            const n = Math.floor(d / 16);
            if (n > 1 && (x !== p.x || y !== p.y)) {
              for (let k = 1; k < n; k++) {
                steps.push({
                  t: 'move', x: Math.round(p.x + (x - p.x) * k / n),
                  y: Math.round(p.y + (y - p.y) * k / n), pointerType, src: id,
                });
                steps.push({ t: 'tick', ms: d / n });
              }
              spent = Math.max(spent, d * (n - 1) / n);
            }
            p.x = x;
            p.y = y;
            steps.push({ t: 'move', x, y, pointerType, src: id });
          } else if (a.type === 'pointerDown') {
            steps.push({ t: 'down', button: a.button | 0, pointerType, src: id });
          } else if (a.type === 'pointerUp') {
            steps.push({ t: 'up', button: a.button | 0, pointerType, src: id });
          }
        } else if (type === 'wheel') {
          if (a.type === 'scroll') {
            let x = Math.trunc(Number(a.x) || 0);
            let y = Math.trunc(Number(a.y) || 0);
            if (a.origin && typeof a.origin === 'object') {
              const [cx, cy] = centre(a.origin);
              x += cx;
              y += cy;
            }
            steps.push({ t: 'wheel', x, y, dx: Number(a.deltaX) || 0, dy: Number(a.deltaY) || 0 });
          }
        }
      }
      steps.push({ t: 'tick', ms: Math.max(0, duration - spent) });
    }
    return perform(steps);
  };

  internal.get_window_rect = async function () {
    return { x: 0, y: 0, width: window.outerWidth, height: window.outerHeight };
  };

  // ---------------------------------------------------------- permissions

  // `test_driver.set_permission()`: the runner keeps the state for the
  // rest of the test (`permissions.query()`, capture requests).
  internal.set_permission = async function (params, context) {
    const name = params && params.descriptor && String(params.descriptor.name);
    const state = params && String(params.state);
    if (!name || !['granted', 'denied', 'prompt'].includes(state)) {
      throw new Error(`invalid set_permission() parameters`);
    }
    return perform([{ t: 'permission', name, state }]);
  };

  // ------------------------------------------------------------- webauthn

  // WebDriver's virtual authenticators (https://w3c.github.io/webauthn/#sctn-automation).
  const webauthn = (command, args) => perform([Object.assign({ t: 'webauthn', command }, args)]);
  internal.add_virtual_authenticator = (config) => webauthn('add', { config });
  internal.remove_virtual_authenticator = (authenticator) => webauthn('remove', { authenticator });
  internal.add_credential = (authenticator, credential) => webauthn('add_credential', { authenticator, credential });
  internal.get_credentials = (authenticator) => webauthn('get_credentials', { authenticator });
  internal.remove_credential = (authenticator, credential) => webauthn('remove_credential', { authenticator, credential });
  internal.remove_all_credentials = (authenticator) => webauthn('remove_all_credentials', { authenticator });
  internal.set_user_verified = (authenticator, uv) => webauthn('set_user_verified', { authenticator, verified: !!(uv && uv.isUserVerified) });
})();
