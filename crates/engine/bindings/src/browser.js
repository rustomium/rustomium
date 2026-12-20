// Page features that need the browser (see browser.rs): `input.files` and
// the file chooser, permissions (`navigator.permissions`, `Notification`),
// the Fullscreen API and `window.print()`. Runs once per window realm
// after the other preludes and receives its natives as `N`.
(function (N) {
  'use strict';
  const G = globalThis;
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
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  // Event handler IDL attributes backed by listeners.
  const handler = (P, type) => {
    const slot = new WeakMap();
    getter(P, 'on' + type, function () { return slot.get(this) || null; }, function (v) {
      const old = slot.get(this);
      if (old) this.removeEventListener(type, old);
      if (typeof v === 'function') {
        slot.set(this, v);
        this.addEventListener(type, v);
      } else {
        slot.delete(this);
      }
    });
  };

  // ------------------------------------------------------------ FileList, input.files
  // https://w3c.github.io/FileAPI/#filelist-section,
  // https://html.spec.whatwg.org/multipage/input.html#dom-input-files
  const listItems = new WeakMap();
  class FileList {
    constructor(token, items) {
      if (token !== TOKEN) illegal();
      listItems.set(this, items);
      for (let i = 0; i < items.length; i++) {
        Object.defineProperty(this, i, { value: items[i], enumerable: true, configurable: true });
      }
    }
    get length() { return listItems.get(this).length; }
    item(index) {
      const items = listItems.get(this);
      const i = index >>> 0;
      return i < items.length ? items[i] : null;
    }
    *[Symbol.iterator]() { yield* listItems.get(this); }
  }
  tag(FileList, 'FileList');
  global('FileList', FileList);
  // For structured serialization (IndexedDB): FileList is serializable.
  Object.defineProperty(G, '__rustomiumFileList', {
    value: Object.freeze({
      is: (v) => listItems.has(v),
      items: (v) => listItems.get(v).slice(),
      make: (items) => new FileList(TOKEN, items),
    }),
    configurable: true, enumerable: false, writable: false,
  });

  if (G.HTMLInputElement) {
    const P = HTMLInputElement.prototype;
    const cache = new WeakMap();
    const typeOf = Object.getOwnPropertyDescriptor(P, 'type');
    const isFile = (el) => (typeOf && typeOf.get ? typeOf.get.call(el) : el.type) === 'file';
    const toFile = (rec) => {
      const f = new G.File([rec[4]], rec[0], { type: rec[1], lastModified: rec[2] });
      if (rec[3]) Object.defineProperty(f, 'webkitRelativePath', { value: rec[3], configurable: true });
      return f;
    };
    getter(P, 'files', function () {
      const version = N.filesVersion(this);
      if (version < 0) return null;
      const c = cache.get(this);
      if (c && c.version === version) return c.list;
      const list = new FileList(TOKEN, (N.files(this) || []).map(toFile));
      cache.set(this, { version, list });
      return list;
    }, function (v) {
      // Only a FileList (e.g. from another input) can be assigned.
      if (!(v instanceof FileList) || !isFile(this)) return;
      const blobBytes = G.__rustomiumFormDataBody;
      const recs = [];
      for (const f of listItems.get(v)) {
        const r = typeof blobBytes === 'function' ? blobBytes(f) : null;
        recs.push([f.name, f.type, f.lastModified, f.webkitRelativePath || '', r ? r[1] : new ArrayBuffer(0)]);
      }
      N.setFiles(this, recs);
      cache.set(this, { version: N.filesVersion(this), list: v });
    });
    // https://html.spec.whatwg.org/multipage/input.html#dom-input-showpicker
    const prevShowPicker = P.showPicker;
    method(P, 'showPicker', function showPicker() {
      if (!isFile(this)) {
        if (typeof prevShowPicker === 'function') return prevShowPicker.call(this);
        return undefined;
      }
      if (this.disabled || this.readOnly) {
        throw new DOMException('HTMLInputElement::showPicker() cannot be used on immutable controls.', 'InvalidStateError');
      }
      if (!N.activation(false)) {
        throw new DOMException('HTMLInputElement::showPicker() requires a user gesture.', 'NotAllowedError');
      }
      N.pickFiles(this);
      return undefined;
    });
    // `webkitdirectory` (reflects the content attribute).
    if (!('webkitdirectory' in P)) {
      getter(P, 'webkitdirectory', function () { return this.hasAttribute('webkitdirectory'); }, function (v) {
        if (v) this.setAttribute('webkitdirectory', ''); else this.removeAttribute('webkitdirectory');
      });
    }
    if (!('webkitEntries' in P)) getter(P, 'webkitEntries', function () { return []; });
  }

  // ------------------------------------------------------------ permissions
  // https://w3c.github.io/permissions/ — states come from the browser's
  // permission store; features we do not implement are "denied".
  const KNOWN = ['accelerometer', 'ambient-light-sensor', 'background-fetch', 'background-sync',
    'bluetooth', 'camera', 'captured-surface-control', 'clipboard-read', 'clipboard-write',
    'display-capture', 'geolocation', 'gyroscope', 'idle-detection', 'keyboard-lock', 'local-fonts',
    'magnetometer', 'microphone', 'midi', 'nfc', 'notifications', 'payment-handler',
    'periodic-background-sync', 'persistent-storage', 'pointer-lock', 'push', 'screen-wake-lock',
    'speaker-selection', 'storage-access', 'system-wake-lock', 'top-level-storage-access',
    'window-management'];
  const stateOf = (name) => {
    // Writing to the clipboard needs only a user gesture.
    if (name === 'clipboard-write') return 'granted';
    // Powerful features need a secure context.
    if (G.isSecureContext === false) return 'denied';
    return N.permission(name);
  };
  const statuses = new Set();
  // Internal slots (not own properties: scripts enumerate them).
  const slots = new WeakMap();
  const slotOf = (s) => {
    const v = slots.get(s);
    if (!v) throw new TypeError('Illegal invocation');
    return v;
  };
  class PermissionStatus extends EventTarget {
    constructor(token, name) {
      if (token !== TOKEN) illegal();
      super();
      slots.set(this, { name, state: stateOf(name) });
    }
    get name() { return slotOf(this).name; }
    get state() { return slotOf(this).state; }
  }
  handler(PermissionStatus.prototype, 'change');
  tag(PermissionStatus, 'PermissionStatus');
  class Permissions {
    constructor(token) { if (token !== TOKEN) illegal(); }
    query(desc) {
      try {
        if (desc === null || typeof desc !== 'object' || desc.name === undefined) {
          throw new TypeError("Failed to execute 'query' on 'Permissions': Failed to read the 'name' property from 'PermissionDescriptor': Required member is undefined.");
        }
        const name = String(desc.name);
        if (!KNOWN.includes(name)) {
          throw new TypeError(`Failed to execute 'query' on 'Permissions': Failed to read the 'name' property from 'PermissionDescriptor': The provided value '${name}' is not a valid enum value of type PermissionName.`);
        }
        const s = new PermissionStatus(TOKEN, name);
        // Kept (weakly enough: one per query) so changes fire `change`.
        statuses.add(new WeakRef(s));
        return Promise.resolve(s);
      } catch (e) {
        return Promise.reject(e);
      }
    }
  }
  tag(Permissions, 'Permissions');
  global('PermissionStatus', PermissionStatus);
  global('Permissions', Permissions);
  if (G.Navigator) {
    const perms = new Permissions(TOKEN);
    getter(Navigator.prototype, 'permissions', function () { return perms; });
  }
  // The browser changed a permission (prompt answered, site settings).
  N.setHook('permissionsChanged', () => {
    for (const ref of [...statuses]) {
      const s = ref.deref();
      if (!s) { statuses.delete(ref); continue; }
      const slot = slots.get(s);
      const now = stateOf(slot.name);
      if (now !== slot.state) {
        slot.state = now;
        s.dispatchEvent(new Event('change'));
      }
    }
    return true;
  });

  // Asks the browser for permission `name`: needs transient user
  // activation (otherwise the current state stays).
  const askPermission = (name) => new Promise((resolve) => {
    const now = stateOf(name);
    if (now !== 'prompt' || !N.activation(false) || !N.request('permission', name, (s) => resolve(String(s)))) {
      resolve(now);
    }
  });

  // ------------------------------------------------------------ geolocation, media devices
  // Not implemented: the permission is "denied", so requests fail the way
  // a blocked site's do (no exceptions thrown at the call).
  if (G.Navigator && !('geolocation' in Navigator.prototype)) {
    class GeolocationPositionError {
      constructor(token) { if (token !== TOKEN) illegal(); }
      get code() { return 1; }
      get message() { return 'User denied Geolocation'; }
    }
    for (const [k, v] of [['PERMISSION_DENIED', 1], ['POSITION_UNAVAILABLE', 2], ['TIMEOUT', 3]]) {
      Object.defineProperty(GeolocationPositionError, k, { value: v, enumerable: true });
      Object.defineProperty(GeolocationPositionError.prototype, k, { value: v, enumerable: true });
    }
    tag(GeolocationPositionError, 'GeolocationPositionError');
    let watches = 0;
    const deny = (error) => {
      if (typeof error === 'function') setTimeout(() => error.call(undefined, new GeolocationPositionError(TOKEN)), 0);
    };
    class Geolocation {
      constructor(token) { if (token !== TOKEN) illegal(); }
      getCurrentPosition(success, error) {
        if (typeof success !== 'function') throw new TypeError("Failed to execute 'getCurrentPosition' on 'Geolocation': The callback provided as parameter 1 is not a function.");
        deny(error);
      }
      watchPosition(success, error) {
        if (typeof success !== 'function') throw new TypeError("Failed to execute 'watchPosition' on 'Geolocation': The callback provided as parameter 1 is not a function.");
        deny(error);
        return ++watches;
      }
      clearWatch() {}
    }
    tag(Geolocation, 'Geolocation');
    global('Geolocation', Geolocation);
    global('GeolocationPositionError', GeolocationPositionError);
    const geo = new Geolocation(TOKEN);
    getter(Navigator.prototype, 'geolocation', function () { return geo; });
  }
  // [SecureContext]: whether the context is secure is only known after the
  // preludes ran (`isSecureContext` was not set yet here, so no page had
  // `navigator.mediaDevices`); the getter answers `undefined` in insecure
  // contexts instead.
  // The API itself lives in the WebRTC prelude (webrtc.js, loaded on first
  // use); these stubs load it, and it replaces them.
  if (G.Navigator && !('mediaDevices' in Navigator.prototype)) {
    const mdGetter = function () {
      if (!G.isSecureContext) return undefined;
      void G.RTCPeerConnection;
      const d = Object.getOwnPropertyDescriptor(Navigator.prototype, 'mediaDevices');
      return d && d.get && d.get !== mdGetter ? d.get.call(this) : undefined;
    };
    getter(Navigator.prototype, 'mediaDevices', mdGetter);
    for (const name of ['getUserMedia', 'webkitGetUserMedia']) {
      const stub = function (...args) {
        void G.RTCPeerConnection;
        const f = Navigator.prototype[name];
        if (typeof f === 'function' && f !== stub) return f.apply(this, args);
        return undefined;
      };
      Object.defineProperty(stub, 'name', { value: name });
      Object.defineProperty(Navigator.prototype, name, { value: stub, writable: true, configurable: true, enumerable: true });
    }
  }

  // ------------------------------------------------------------ Notification
  // https://notifications.spec.whatwg.org/ — shown as toasts in the
  // browser window.
  if (G.EventTarget) {
    const toNotif = (s) => (s === 'prompt' ? 'default' : s);
    class Notification extends EventTarget {
      constructor(title, options = {}) {
        if (arguments.length < 1) throw new TypeError("Failed to construct 'Notification': 1 argument required, but only 0 present.");
        super();
        const o = options === null || options === undefined ? {} : options;
        this._title = String(title);
        this._body = o.body === undefined ? '' : String(o.body);
        this._tag = o.tag === undefined ? '' : String(o.tag);
        this._icon = o.icon === undefined ? '' : String(o.icon);
        this._lang = o.lang === undefined ? '' : String(o.lang);
        this._dir = o.dir === undefined ? 'auto' : String(o.dir);
        this._data = o.data === undefined ? null : o.data;
        this._silent = o.silent === undefined ? null : !!o.silent;
        this._requireInteraction = !!o.requireInteraction;
        const granted = stateOf('notifications') === 'granted';
        setTimeout(() => {
          if (granted && N.notify(this._title, this._body)) this.dispatchEvent(new Event('show'));
          else this.dispatchEvent(new Event('error'));
        }, 0);
      }
      static get permission() { return toNotif(stateOf('notifications')); }
      static get maxActions() { return 0; }
      static requestPermission(callback) {
        return askPermission('notifications').then((s) => {
          const r = toNotif(s);
          if (typeof callback === 'function') {
            try { callback(r); } catch (e) { setTimeout(() => { throw e; }, 0); }
          }
          return r;
        });
      }
      get title() { return this._title; }
      get body() { return this._body; }
      get tag() { return this._tag; }
      get icon() { return this._icon; }
      get lang() { return this._lang; }
      get dir() { return this._dir; }
      get data() { return this._data; }
      get silent() { return this._silent; }
      get requireInteraction() { return this._requireInteraction; }
      get badge() { return ''; }
      get image() { return ''; }
      get timestamp() { return Date.now(); }
      get renotify() { return false; }
      get actions() { return []; }
      get vibrate() { return []; }
      close() {
        if (this._closed) return;
        this._closed = true;
        setTimeout(() => this.dispatchEvent(new Event('close')), 0);
      }
    }
    for (const t of ['click', 'show', 'error', 'close']) handler(Notification.prototype, t);
    tag(Notification, 'Notification');
    global('Notification', Notification);
  }

  // ------------------------------------------------------------ Keyboard API
  // https://wicg.github.io/keyboard-map/ and https://wicg.github.io/keyboard-lock/
  // ([SecureContext]: removed from insecure contexts, see crypto.rs). The
  // layout map comes from the browser (the OS keyboard layout: renderers
  // cannot ask the OS); the `keyboard-map` permissions policy (default
  // 'self') denies it to cross-origin frames, as Chrome does.
  if (G.Navigator) {
    const layouts = new WeakMap();
    const layoutOf = (m) => {
      const l = layouts.get(m);
      if (!l) throw new TypeError('Illegal invocation');
      return l;
    };
    // The `KeyboardLayoutMap Iterator` objects of the maplike methods.
    const IterProto = Object.create(Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())));
    const iterInner = new WeakMap();
    Object.defineProperty(IterProto, 'next', {
      value: function next() {
        const it = iterInner.get(this);
        if (!it) throw new TypeError('Illegal invocation');
        return it.next();
      },
      writable: true, configurable: true, enumerable: true,
    });
    Object.defineProperty(IterProto, Symbol.toStringTag, { value: 'KeyboardLayoutMap Iterator', configurable: true });
    const iter = (inner) => {
      const it = Object.create(IterProto);
      iterInner.set(it, inner);
      return it;
    };
    class KeyboardLayoutMap {
      constructor(token, entries) {
        if (token !== TOKEN) illegal();
        layouts.set(this, new Map(entries));
      }
      get size() { return layoutOf(this).size; }
      entries() { return iter(layoutOf(this).entries()); }
      keys() { return iter(layoutOf(this).keys()); }
      values() { return iter(layoutOf(this).values()); }
      forEach(callback, thisArg) {
        const l = layoutOf(this);
        if (typeof callback !== 'function') throw new TypeError("Failed to execute 'forEach' on 'KeyboardLayoutMap': The callback provided as parameter 1 is not a function.");
        for (const [k, v] of l) callback.call(thisArg, v, k, this);
      }
      get(key) {
        const v = layoutOf(this).get(String(key));
        return v === undefined ? undefined : v;
      }
      has(key) { return layoutOf(this).has(String(key)); }
    }
    Object.defineProperty(KeyboardLayoutMap.prototype, Symbol.iterator, {
      value: KeyboardLayoutMap.prototype.entries, writable: true, configurable: true,
    });
    tag(KeyboardLayoutMap, 'KeyboardLayoutMap');
    // The `KeyboardEvent.code` values `lock()` accepts
    // (https://w3c.github.io/uievents-code/).
    const CODES = new Set([
      'Backquote', 'Backslash', 'BracketLeft', 'BracketRight', 'Comma', 'Equal', 'IntlBackslash',
      'IntlRo', 'IntlYen', 'Minus', 'Period', 'Quote', 'Semicolon', 'Slash', 'AltLeft', 'AltRight',
      'Backspace', 'CapsLock', 'ContextMenu', 'ControlLeft', 'ControlRight', 'Enter', 'MetaLeft',
      'MetaRight', 'ShiftLeft', 'ShiftRight', 'Space', 'Tab', 'Convert', 'KanaMode', 'Lang1',
      'Lang2', 'Lang3', 'Lang4', 'Lang5', 'NonConvert', 'Delete', 'End', 'Help', 'Home', 'Insert',
      'PageDown', 'PageUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'ArrowUp', 'NumLock',
      'NumpadAdd', 'NumpadBackspace', 'NumpadClear', 'NumpadClearEntry', 'NumpadComma',
      'NumpadDecimal', 'NumpadDivide', 'NumpadEnter', 'NumpadEqual', 'NumpadHash',
      'NumpadMemoryAdd', 'NumpadMemoryClear', 'NumpadMemoryRecall', 'NumpadMemoryStore',
      'NumpadMemorySubtract', 'NumpadMultiply', 'NumpadParenLeft', 'NumpadParenRight',
      'NumpadStar', 'NumpadSubtract', 'Escape', 'Fn', 'FnLock', 'PrintScreen', 'ScrollLock',
      'Pause', 'BrowserBack', 'BrowserFavorites', 'BrowserForward', 'BrowserHome',
      'BrowserRefresh', 'BrowserSearch', 'BrowserStop', 'Eject', 'LaunchApp1', 'LaunchApp2',
      'LaunchMail', 'MediaPlayPause', 'MediaSelect', 'MediaStop', 'MediaTrackNext',
      'MediaTrackPrevious', 'Power', 'Sleep', 'AudioVolumeDown', 'AudioVolumeMute',
      'AudioVolumeUp', 'WakeUp', 'Hyper', 'Super', 'Turbo', 'Abort', 'Resume', 'Suspend', 'Again',
      'Copy', 'Cut', 'Find', 'Open', 'Paste', 'Props', 'Select', 'Undo', 'Hiragana', 'Katakana',
    ]);
    for (let i = 0; i < 26; i++) CODES.add('Key' + String.fromCharCode(65 + i));
    for (let i = 0; i < 10; i++) { CODES.add('Digit' + i); CODES.add('Numpad' + i); }
    for (let i = 1; i <= 24; i++) CODES.add('F' + i);
    class Keyboard {
      constructor(token) { if (token !== TOKEN) illegal(); }
      getLayoutMap() {
        return new Promise((resolve, reject) => {
          if (!N.policyAllowed(G.document, 'keyboard-map')) {
            reject(new DOMException('getLayoutMap() must be called from a top-level browsing context or allowed by the permission policy.', 'SecurityError'));
            return;
          }
          const sent = N.request('keyboardLayout', null, (entries) => {
            if (Array.isArray(entries)) resolve(new KeyboardLayoutMap(TOKEN, entries));
            else reject(new DOMException('Failed to get keyboard layout map.', 'InvalidStateError'));
          });
          if (!sent) reject(new DOMException('Failed to get keyboard layout map.', 'InvalidStateError'));
        });
      }
      lock(keyCodes) {
        let codes;
        try {
          if (keyCodes === undefined) codes = [];
          else if (keyCodes === null || (typeof keyCodes !== 'object' && typeof keyCodes !== 'function') || typeof keyCodes[Symbol.iterator] !== 'function') {
            throw new TypeError("Failed to execute 'lock' on 'Keyboard': The provided value cannot be converted to a sequence.");
          } else codes = Array.from(keyCodes, String);
        } catch (e) {
          return Promise.reject(e);
        }
        if (!N.isTopLevel()) {
          return Promise.reject(new DOMException("Failed to execute 'lock' on 'Keyboard': lock() must be called from a primary top-level browsing context.", 'InvalidStateError'));
        }
        if (codes.length > 0 && !codes.some((c) => CODES.has(c))) {
          return Promise.reject(new DOMException('No valid key codes passed into lock().', 'InvalidAccessError'));
        }
        // System keys are only captured in fullscreen, which we do not
        // capture keys in (Esc always leaves it): the request succeeds,
        // as Chrome's does outside fullscreen, without effect.
        return Promise.resolve(undefined);
      }
      unlock() {}
    }
    tag(Keyboard, 'Keyboard');
    global('Keyboard', Keyboard);
    global('KeyboardLayoutMap', KeyboardLayoutMap);
    const keyboard = new Keyboard(TOKEN);
    getter(Navigator.prototype, 'keyboard', Object.getOwnPropertyDescriptor({ get keyboard() { return keyboard; } }, 'keyboard').get);
  }

  // ------------------------------------------------------------ Battery Status API
  // https://w3c.github.io/battery/ ([SecureContext]). The status comes from
  // the browser (the OS power status, or a desktop's without a battery:
  // charging, level 1). Like Chrome, cross-origin frames get it too (Chrome
  // does not enforce the spec's `battery` permissions policy).
  if (G.Navigator && G.EventTarget) {
    const POLL_MS = 30000;
    const states = new WeakMap();
    const stateOfBattery = (b) => {
      const s = states.get(b);
      if (!s) throw new TypeError('Illegal invocation');
      return s;
    };
    class BatteryManager extends EventTarget {
      constructor(token) {
        if (token !== TOKEN) illegal();
        super();
        states.set(this, [true, 0, Infinity, 1]);
      }
      get charging() { return stateOfBattery(this)[0]; }
      get chargingTime() { return stateOfBattery(this)[1]; }
      get dischargingTime() { return stateOfBattery(this)[2]; }
      get level() { return stateOfBattery(this)[3]; }
    }
    for (const t of ['chargingchange', 'chargingtimechange', 'dischargingtimechange', 'levelchange']) {
      handler(BatteryManager.prototype, t);
    }
    tag(BatteryManager, 'BatteryManager');
    global('BatteryManager', BatteryManager);
    // The browser's status: [charging, chargingTime, dischargingTime,
    // level] (times in seconds, -1: unknown, i.e. Infinity).
    const status = (s) => {
      if (!Array.isArray(s) || s.length !== 4) return null;
      const t = (v) => (typeof v === 'number' && v >= 0 ? v : Infinity);
      return [!!s[0], t(s[1]), t(s[2]), Math.min(1, Math.max(0, +s[3] || 0))];
    };
    let promise = null;
    let manager = null;
    const update = (s) => {
      const now = status(s);
      if (!now || !manager) return;
      const old = states.get(manager);
      states.set(manager, now);
      const names = ['chargingchange', 'chargingtimechange', 'dischargingtimechange', 'levelchange'];
      for (let i = 0; i < 4; i++) {
        if (old[i] !== now[i]) manager.dispatchEvent(new Event(names[i]));
      }
    };
    // Status changes: asked again now and then (the OS does not tell
    // renderers).
    const poll = () => {
      setTimeout(() => {
        if (N.request('battery', null, update)) poll();
      }, POLL_MS);
    };
    method(Navigator.prototype, 'getBattery', function getBattery() {
      if (promise) return promise;
      promise = new Promise((resolve) => {
        manager = new BatteryManager(TOKEN);
        const done = (s) => {
          const now = status(s);
          if (now) states.set(manager, now);
          resolve(manager);
          poll();
        };
        if (!N.request('battery', null, done)) resolve(manager);
      });
      return promise;
    });
  }

  // ------------------------------------------------------------ Fullscreen API
  // https://fullscreen.spec.whatwg.org/ — one fullscreen element (in the
  // top-level document); the browser window goes fullscreen with it.
  if (G.Element && G.Document) {
    const EP = Element.prototype;
    const DP = Document.prototype;
    let pending = null;
    const fire = (target, type) => {
      const doc = target.ownerDocument || target;
      const e = new Event(type, { bubbles: true, composed: true });
      if (target.isConnected) target.dispatchEvent(e);
      else doc.dispatchEvent(e);
      // The legacy prefixed event, for older scripts.
      const w = new Event('webkit' + type, { bubbles: true, composed: true });
      if (target.isConnected) target.dispatchEvent(w);
      else doc.dispatchEvent(w);
    };
    // The top-level document, or a frame's that the `fullscreen'
    // permissions policy allows (see `N.fullscreenAllowed`).
    const enabled = (doc) => doc === G.document && N.fullscreenAllowed(doc);
    function requestFullscreen(options) {
      const el = this;
      return new Promise((resolve, reject) => {
        const fail = (msg) => {
          setTimeout(() => fire(el, 'fullscreenerror'), 0);
          reject(new TypeError(msg));
        };
        if (!el.isConnected || el.ownerDocument !== G.document) return fail('The element is not connected to the top-level document.');
        if (el.localName === 'dialog' && el.hasAttribute('open') && el.matches(':modal')) return fail('A modal dialog cannot be made fullscreen.');
        if (el.matches(':popover-open')) return fail('A showing popover cannot be made fullscreen.');
        if (N.fullscreenElement() === el) { resolve(); return; }
        if (pending) return fail('A fullscreen request is already pending.');
        if (!N.activation(true)) return fail('Permissions check failed: requestFullscreen() needs a user gesture.');
        pending = el;
        const sent = N.request('fullscreen', true, (ok) => {
          pending = null;
          if (!ok || !el.isConnected) {
            if (ok) N.request('fullscreen', false, () => {});
            fail('Fullscreen request denied.');
            return;
          }
          const old = N.fullscreenElement();
          N.setFullscreen(el);
          if (old && old !== el) fire(old, 'fullscreenchange');
          fire(el, 'fullscreenchange');
          resolve();
        });
        if (!sent) { pending = null; fail('Fullscreen is not supported here.'); }
      });
    }
    method(EP, 'requestFullscreen', requestFullscreen);
    method(EP, 'webkitRequestFullscreen', function webkitRequestFullscreen() { requestFullscreen.call(this).catch(() => {}); });
    method(EP, 'webkitRequestFullScreen', function webkitRequestFullScreen() { requestFullscreen.call(this).catch(() => {}); });
    const leave = () => {
      const old = N.fullscreenElement();
      N.setFullscreen(null);
      if (old) fire(old, 'fullscreenchange');
    };
    function exitFullscreen() {
      const doc = this;
      return new Promise((resolve, reject) => {
        if (!(doc instanceof Document) || doc !== G.document || !N.fullscreenElement()) {
          reject(new TypeError('Document not active or not in fullscreen.'));
          return;
        }
        const sent = N.request('fullscreen', false, () => { leave(); resolve(); });
        if (!sent) { leave(); resolve(); }
      });
    }
    method(DP, 'exitFullscreen', exitFullscreen);
    method(DP, 'webkitExitFullscreen', function webkitExitFullscreen() { exitFullscreen.call(this).catch(() => {}); });
    method(DP, 'webkitCancelFullScreen', function webkitCancelFullScreen() { exitFullscreen.call(this).catch(() => {}); });
    const fsElement = function () {
      if (this !== G.document) return null;
      return N.fullscreenElement();
    };
    getter(DP, 'fullscreenElement', fsElement);
    getter(DP, 'webkitFullscreenElement', fsElement);
    getter(DP, 'webkitCurrentFullScreenElement', fsElement);
    getter(DP, 'fullscreenEnabled', function () { return enabled(this); });
    getter(DP, 'webkitFullscreenEnabled', function () { return enabled(this); });
    getter(DP, 'fullscreen', function () { return this === G.document && N.fullscreenElement() !== null; });
    getter(DP, 'webkitIsFullScreen', function () { return this === G.document && N.fullscreenElement() !== null; });
    if (G.ShadowRoot) getter(ShadowRoot.prototype, 'fullscreenElement', function () { return null; });
    for (const P of [EP, DP]) {
      for (const t of ['fullscreenchange', 'fullscreenerror']) {
        if (!Object.prototype.hasOwnProperty.call(P, 'on' + t)) handler(P, t);
      }
    }
    // The browser left fullscreen (Esc, F11, another tab).
    N.setHook('fullscreenExited', () => {
      if (N.fullscreenElement()) leave();
      return true;
    });
  }

  // ------------------------------------------------------------ Pointer Lock
  // https://w3c.github.io/pointerlock/ — one lock target per page; while
  // locked the browser hides and holds the cursor, mouse events go to the
  // target with `movementX`/`movementY` deltas, and Esc unlocks.
  if (G.Element && G.Document) {
    const EP = Element.prototype;
    const DP = Document.prototype;
    let pending = null;
    let unadjusted = false;
    // Documents that left a lock with `exitPointerLock()` may lock again
    // without a user gesture.
    const released = new WeakSet();
    const docOf = (el) => el.ownerDocument;
    const fire = (doc, type) => doc.dispatchEvent(new Event(type));
    const later = (f) => setTimeout(f, 0);
    const unlocked = () => {
      const old = N.pointerLockElement(true);
      if (!old) return;
      N.setPointerLock(null);
      fire(docOf(old), 'pointerlockchange');
    };
    function requestPointerLock(options) {
      const el = this;
      let raw = false;
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object' && typeof options !== 'function') {
          return Promise.reject(new TypeError("Failed to execute 'requestPointerLock' on 'Element': The provided value is not of type 'PointerLockOptions'."));
        }
        raw = !!options.unadjustedMovement;
      }
      return new Promise((resolve, reject) => {
        const doc = docOf(el);
        const fail = (name, msg) => {
          later(() => fire(doc, 'pointerlockerror'));
          reject(new DOMException(msg, name));
        };
        if (!el.isConnected) return fail('WrongDocumentError', 'Target Element is not connected.');
        const current = N.pointerLockElement(false);
        if (current) {
          // Locked: the target and the options may change without a
          // gesture.
          if (current === el && raw === unadjusted) { resolve(); return; }
          const swap = () => {
            unadjusted = raw;
            N.setPointerLock(el);
            fire(doc, 'pointerlockchange');
            resolve();
          };
          if (raw === unadjusted) { swap(); return; }
          const sent = N.request('pointerLock', raw ? 2 : 1, (ok) => {
            if (!ok) return fail('NotSupportedError', 'The pointer could not be relocked.');
            swap();
          });
          if (!sent) fail('NotSupportedError', 'Pointer lock is not supported here.');
          return;
        }
        if (pending) return fail('InUseAttributeError', 'Pointer lock is pending.');
        if (!released.has(doc) && !N.activation(false)) {
          return fail('NotAllowedError', 'The root document of this element is not valid for pointer lock.');
        }
        if (doc.visibilityState === 'hidden') return fail('WrongDocumentError', 'The document is hidden.');
        pending = el;
        const sent = N.request('pointerLock', raw ? 2 : 1, (ok) => {
          pending = null;
          if (!ok) return fail('NotAllowedError', 'Pointer lock was denied.');
          if (!el.isConnected) {
            N.request('pointerLock', 0, () => {});
            return fail('WrongDocumentError', 'Target Element is not connected.');
          }
          unadjusted = raw;
          N.setPointerLock(el);
          fire(doc, 'pointerlockchange');
          resolve();
        });
        if (!sent) { pending = null; fail('NotSupportedError', 'Pointer lock is not supported here.'); }
      });
    }
    method(EP, 'requestPointerLock', requestPointerLock);
    method(DP, 'exitPointerLock', function exitPointerLock() {
      const el = N.pointerLockElement(true);
      if (!el || docOf(el) !== this) return;
      released.add(this);
      const sent = N.request('pointerLock', 0, unlocked);
      if (!sent) later(unlocked);
    });
    // The lock target, retargeted against `root` (a document or a shadow
    // root): the shadow host in `root`'s tree that contains it.
    const retarget = (root) => {
      let n = N.pointerLockElement(false);
      while (n) {
        const r = n.getRootNode();
        if (r === root) return n;
        n = r instanceof ShadowRoot ? r.host : null;
      }
      return null;
    };
    getter(DP, 'pointerLockElement', function () { return retarget(this); });
    if (G.ShadowRoot) getter(ShadowRoot.prototype, 'pointerLockElement', function () { return retarget(this); });
    for (const t of ['pointerlockchange', 'pointerlockerror']) {
      if (!Object.prototype.hasOwnProperty.call(DP, 'on' + t)) handler(DP, t);
    }
    // The browser unlocked (Esc, focus lost, a tab switch).
    N.setHook('pointerLockExited', () => { unlocked(); return true; });
    // The target left the document.
    N.setHook('pointerLockRemoved', () => {
      later(() => {
        const el = N.pointerLockElement(true);
        if (!el || el.isConnected) return;
        N.request('pointerLock', 0, () => {});
        unlocked();
      });
      return true;
    });
  }

  // ------------------------------------------------------------ print()
  // https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#printing
  {
    const owner = Object.prototype.hasOwnProperty.call(G, 'print') || !G.Window ? G : Window.prototype;
    // One print session at a time: the browser's print preview (Ctrl+P,
    // the menu, or this method) starts and ends it.
    let printing = false;
    const begin = () => {
      if (printing) return;
      printing = true;
      G.dispatchEvent(new Event('beforeprint'));
    };
    const end = () => {
      if (!printing) return;
      printing = false;
      G.dispatchEvent(new Event('afterprint'));
    };
    N.setHook('printBegin', () => { begin(); return true; });
    N.setHook('printEnd', () => { end(); return true; });
    method(owner, 'print', function print() {
      if (printing) return;
      begin();
      if (!N.request('print', null, end)) end();
    });
  }
  // ------------------------------------------------------------ document.permissionsPolicy
  // https://w3c.github.io/webappsec-permissions-policy/#the-policy-object
  // The policy-controlled features this engine checks; an inherited
  // policy follows the frames' `allow` attributes (see browser.rs).
  if (G.Document) {
    const FEATURES = ['camera', 'fullscreen', 'gamepad', 'keyboard-map', 'microphone'];
    const docOf = new WeakMap();
    class PermissionsPolicy {
      constructor() { illegal(); }
      allowsFeature(feature, origin) {
        feature = String(feature);
        if (!FEATURES.includes(feature)) return false;
        const doc = docOf.get(this);
        if (!doc || !N.policyAllowed(doc, feature)) return false;
        if (origin === undefined) return true;
        let o;
        try { o = new URL(String(origin)).origin; } catch (e) { return false; }
        // Other origins than the document's: only features allowed
        // everywhere by default.
        return o === doc.defaultView?.origin || feature === 'gamepad' || feature === 'keyboard-map';
      }
      features() { return FEATURES.slice(); }
      allowedFeatures() { return FEATURES.filter((f) => this.allowsFeature(f)); }
      getAllowlistForFeature(feature) {
        feature = String(feature);
        if (!this.allowsFeature(feature)) return [];
        if (feature === 'gamepad' || feature === 'keyboard-map') return ['*'];
        const o = docOf.get(this).defaultView?.origin;
        return o && o !== 'null' ? [o] : [];
      }
    }
    tag(PermissionsPolicy, 'PermissionsPolicy');
    global('PermissionsPolicy', PermissionsPolicy);
    const policies = new WeakMap();
    getter(Document.prototype, 'permissionsPolicy', function () {
      let p = policies.get(this);
      if (!p) {
        p = Object.create(PermissionsPolicy.prototype);
        docOf.set(p, this);
        policies.set(this, p);
      }
      return p;
    });
  }
})
