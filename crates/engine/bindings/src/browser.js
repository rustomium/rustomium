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
    const NO_READONLY = new Set(['button', 'checkbox', 'color', 'file', 'hidden', 'image', 'radio', 'range', 'reset', 'submit']);
    method(P, 'showPicker', function showPicker() {
      const file = isFile(this);
      if (!file && typeof prevShowPicker === 'function') return prevShowPicker.call(this);
      // `readonly` applies to the text and date types only.
      const readonly = this.readOnly && !NO_READONLY.has(this.type);
      if (this.disabled || readonly) {
        throw new DOMException('HTMLInputElement::showPicker() cannot be used on immutable controls.', 'InvalidStateError');
      }
      if (!N.activation(false)) {
        throw new DOMException('HTMLInputElement::showPicker() requires a user gesture.', 'NotAllowedError');
      }
      // (Showing a picker consumes the activation.)
      if (file) N.pickFiles(this);
      else N.activation(true);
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
    // At the element if it is still in the document, else the document.
    const fire = (target, type) => {
      const at = target.isConnected && target.ownerDocument === G.document ? target : G.document;
      at.dispatchEvent(new Event(type, { bubbles: true, composed: true }));
      // The legacy prefixed event, for older scripts.
      at.dispatchEvent(new Event('webkit' + type, { bubbles: true, composed: true }));
    };
    // The top-level document, or a frame's that the `fullscreen'
    // permissions policy allows (see `N.fullscreenAllowed`).
    const enabled = (doc) => doc === G.document && N.fullscreenAllowed(doc);
    // An element removed from the document leaves fullscreen: seen by
    // observers of its tree (and of the hosts' trees around it) while it
    // is the fullscreen element.
    let shown = null;
    let watcher = null;
    const watch = (el) => {
      if (watcher) watcher.disconnect();
      watcher = null;
      shown = el;
      if (!el || typeof G.MutationObserver !== 'function') return;
      watcher = new MutationObserver(() => {
        if (!shown || (shown.isConnected && shown.ownerDocument === G.document)) return;
        N.request('fullscreen', false, () => {});
        leave();
      });
      for (let root = el.getRootNode(); root; root = root.host ? root.host.getRootNode() : null) {
        watcher.observe(root, { childList: true, subtree: true });
      }
    };
    const checkOptions = (options) => {
      if (options === undefined || options === null) return;
      if (typeof options !== 'object' && typeof options !== 'function') {
        throw new TypeError("Failed to execute 'requestFullscreen' on 'Element': The provided value is not of type 'FullscreenOptions'.");
      }
      const ui = options.navigationUI;
      if (ui !== undefined && !['auto', 'show', 'hide'].includes(String(ui))) {
        throw new TypeError(`Failed to execute 'requestFullscreen' on 'Element': The provided value '${ui}' is not a valid enum value of type FullscreenNavigationUI.`);
      }
    };
    function requestFullscreen(...args) {
      const el = this;
      return new Promise((resolve, reject) => {
        checkOptions(args[0]);
        const fail = (msg) => {
          setTimeout(() => fire(el, 'fullscreenerror'), 0);
          reject(new TypeError(msg));
        };
        if (!el.isConnected || el.ownerDocument !== G.document) return fail('The element is not connected to the top-level document.');
        // HTML elements, <svg> and <math> only.
        const ns = el.namespaceURI;
        if (ns !== 'http://www.w3.org/1999/xhtml'
          && !(ns === 'http://www.w3.org/2000/svg' && el.localName === 'svg')
          && !(ns === 'http://www.w3.org/1998/Math/MathML' && el.localName === 'math')) {
          return fail('The element cannot be made fullscreen.');
        }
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
          watch(el);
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
      const old = N.fullscreenElement() || shown;
      watch(null);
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

  // ------------------------------------------------------------ Trusted Types
  // https://w3c.github.io/trusted-types/dist/spec/ — the policy factory and
  // the trusted value types. Sinks take them as strings; there is no
  // `require-trusted-types-for` enforcement yet.
  if (G.Document && G.Window && !Object.prototype.hasOwnProperty.call(G, "trustedTypes")) {
    const TOKEN = {};
    const values = new WeakMap();
    const valueOf = (o, type) => {
      const v = values.get(o);
      if (!v || v[0] !== type) throw new TypeError('Illegal invocation');
      return v[1];
    };
    const makeType = (type) => {
      const C = class {
        constructor(token, value) {
          if (token !== TOKEN) throw new TypeError('Illegal constructor');
          values.set(this, [type, value]);
        }
        toString() { return valueOf(this, type); }
        toJSON() { return valueOf(this, type); }
      };
      Object.defineProperty(C, 'name', { value: type });
      Object.defineProperty(C.prototype, Symbol.toStringTag, { value: type, configurable: true });
      Object.defineProperty(G, type, { value: C, writable: true, configurable: true, enumerable: false });
      return C;
    };
    const TrustedHTML = makeType('TrustedHTML');
    const TrustedScript = makeType('TrustedScript');
    const TrustedScriptURL = makeType('TrustedScriptURL');
    if (typeof TrustedHTML.fromLiteral !== 'function') {
      for (const [C] of [[TrustedHTML], [TrustedScript], [TrustedScriptURL]]) {
        Object.defineProperty(C, 'fromLiteral', {
          value: function fromLiteral(templateStringsArray) {
            if (!Array.isArray(templateStringsArray) || !Array.isArray(templateStringsArray.raw) ||
                templateStringsArray.length !== 1 || !Object.isFrozen(templateStringsArray)) {
              throw new TypeError(`Failed to execute 'fromLiteral' on '${C.name}': Invalid template literal.`);
            }
            return new C(TOKEN, templateStringsArray[0]);
          },
          writable: true, configurable: true,
        });
      }
    }
    const policies = new WeakMap();
    class TrustedTypePolicy {
      constructor(token, name, options) {
        if (token !== TOKEN) throw new TypeError('Illegal constructor');
        policies.set(this, { name, options });
      }
      get name() {
        const p = policies.get(this);
        if (!p) throw new TypeError('Illegal invocation');
        return p.name;
      }
    }
    const create = (kind, C) => function (input, ...args) {
      const p = policies.get(this);
      if (!p) throw new TypeError('Illegal invocation');
      const f = p.options[kind];
      if (typeof f !== 'function') {
        throw new TypeError(`Failed to execute '${kind}' on 'TrustedTypePolicy': Policy ${p.name}'s TrustedTypePolicyOptions did not specify a '${kind}' member.`);
      }
      const r = f.call(undefined, String(input), ...args);
      return new C(TOKEN, r === undefined || r === null ? '' : String(r));
    };
    for (const [k, C] of [['createHTML', TrustedHTML], ['createScript', TrustedScript], ['createScriptURL', TrustedScriptURL]]) {
      Object.defineProperty(TrustedTypePolicy.prototype, k, { value: create(k, C), writable: true, configurable: true, enumerable: true });
    }
    Object.defineProperty(TrustedTypePolicy.prototype, Symbol.toStringTag, { value: 'TrustedTypePolicy', configurable: true });
    const HTML_NS = 'http://www.w3.org/1999/xhtml';
    const SVG_NS = 'http://www.w3.org/2000/svg';
    const XLINK_NS = 'http://www.w3.org/1999/xlink';
    let handlerNames = null;
    const isHandler = (name) => {
      if (!handlerNames) {
        handlerNames = new Set();
        for (const p of [G, G.Window && Window.prototype, Document.prototype, Element.prototype, G.HTMLElement && HTMLElement.prototype,
          G.SVGElement && SVGElement.prototype, G.HTMLBodyElement && HTMLBodyElement.prototype, G.HTMLMediaElement && HTMLMediaElement.prototype]) {
          if (!p) continue;
          for (const k of Object.getOwnPropertyNames(p)) if (/^on[a-z]+$/.test(k)) handlerNames.add(k);
        }
      }
      return handlerNames.has(name);
    };
    // "Should Trusted Type policy creation be blocked by Content Security
    // Policy?", for the `trusted-types` directives of `<meta>` policies
    // (response headers are not applied yet).
    const blockedByCsp = (name) => {
      const d = G.document;
      if (!d || typeof d.querySelectorAll !== 'function') return false;
      for (const m of d.querySelectorAll('meta[http-equiv]')) {
        if (m.getAttribute('http-equiv').trim().toLowerCase() !== 'content-security-policy') continue;
        for (const directive of (m.getAttribute('content') || '').split(';')) {
          const tokens = directive.trim().split(/[\t\n\f\r ]+/).filter((t) => t);
          if (!tokens.length || tokens[0].toLowerCase() !== 'trusted-types') continue;
          const values = tokens.slice(1);
          const lower = values.map((v) => v.toLowerCase());
          if (created.has(name) && !lower.includes("'allow-duplicates'")) return true;
          if (!values.includes(name) && !values.includes('*')) return true;
        }
      }
      return false;
    };
    let factory = null;
    let defaultPolicy = null;
    const created = new Set();
    class TrustedTypePolicyFactory {
      constructor(token) {
        if (token !== TOKEN) throw new TypeError('Illegal constructor');
      }
      createPolicy(policyName, policyOptions) {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': 1 argument required, but only 0 present.");
        const name = String(policyName);
        if (name === 'default' && defaultPolicy) {
          throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy with name \"default\" already exists.");
        }
        const o = policyOptions === undefined || policyOptions === null ? {} : policyOptions;
        if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': The provided value is not of type 'TrustedTypePolicyOptions'.");
        const options = {};
        for (const k of ['createHTML', 'createScript', 'createScriptURL']) {
          const v = o[k];
          if (v !== undefined && v !== null && typeof v !== 'function') {
            throw new TypeError(`Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': The '${k}' property is not a function.`);
          }
          if (v !== undefined && v !== null) options[k] = v;
        }
        if (blockedByCsp(name)) {
          throw new TypeError(`Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy "${name}" disallowed.`);
        }
        const policy = new TrustedTypePolicy(TOKEN, name, options);
        created.add(name);
        if (name === 'default') defaultPolicy = policy;
        return policy;
      }
      isHTML(value) { return values.has(Object(value)) && values.get(value)[0] === 'TrustedHTML'; }
      isScript(value) { return values.has(Object(value)) && values.get(value)[0] === 'TrustedScript'; }
      isScriptURL(value) { return values.has(Object(value)) && values.get(value)[0] === 'TrustedScriptURL'; }
      get emptyHTML() { return new TrustedHTML(TOKEN, ''); }
      get emptyScript() { return new TrustedScript(TOKEN, ''); }
      getAttributeType(tagName, attribute, elementNs = '', attrNs = '') {
        const tag = String(tagName).toLowerCase();
        const attr = String(attribute).toLowerCase();
        const ens = elementNs === null || elementNs === undefined || elementNs === '' ? HTML_NS : String(elementNs);
        const ans = attrNs === null || attrNs === undefined || attrNs === '' ? null : String(attrNs);
        if (ans === null && isHandler(attr)) return 'TrustedScript';
        if (ens === HTML_NS && ans === null) {
          if (tag === 'iframe' && attr === 'srcdoc') return 'TrustedHTML';
          if (tag === 'script' && attr === 'src') return 'TrustedScriptURL';
        }
        if (ens === SVG_NS && tag === 'script' && attr === 'href' && (ans === null || ans === XLINK_NS)) return 'TrustedScriptURL';
        return null;
      }
      getPropertyType(tagName, property, elementNs = '') {
        const tag = String(tagName).toLowerCase();
        const prop = String(property);
        const ens = elementNs === null || elementNs === undefined || elementNs === '' ? HTML_NS : String(elementNs);
        if (ens === HTML_NS) {
          if (tag === 'iframe' && prop === 'srcdoc') return 'TrustedHTML';
          if (tag === 'script') {
            if (prop === 'innerText' || prop === 'textContent' || prop === 'text') return 'TrustedScript';
            if (prop === 'src') return 'TrustedScriptURL';
          }
        }
        if (prop === 'innerHTML' || prop === 'outerHTML') return 'TrustedHTML';
        return null;
      }
      get defaultPolicy() { return defaultPolicy; }
    }
    Object.defineProperty(TrustedTypePolicyFactory.prototype, Symbol.toStringTag, { value: 'TrustedTypePolicyFactory', configurable: true });
    for (const [n, C] of [['TrustedTypePolicy', TrustedTypePolicy], ['TrustedTypePolicyFactory', TrustedTypePolicyFactory]]) {
      Object.defineProperty(G, n, { value: C, writable: true, configurable: true, enumerable: false });
    }
    factory = new TrustedTypePolicyFactory(TOKEN);
    const owner = G.Window && Object.prototype.hasOwnProperty.call(Window.prototype, 'document') ? Window.prototype : G;
    Object.defineProperty(owner, 'trustedTypes', { get() { return factory; }, configurable: true, enumerable: true });
  }

  // ------------------------------------------------------------ HTML Sanitizer
  // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#html-sanitization
  // `Sanitizer`, `setHTML()`, `Document.parseHTML()` and the `sanitizer`
  // option of the unsafe variants. Markup is parsed (inertly, with the
  // same context element) and the tree is then filtered.
  if (G.Element && G.Document && G.Window) {
    const HTML_NS = 'http://www.w3.org/1999/xhtml';
    const SVG_NS = 'http://www.w3.org/2000/svg';
    const MATH_NS = 'http://www.w3.org/1998/Math/MathML';
    const XLINK_NS = 'http://www.w3.org/1999/xlink';
    const NS = { H: HTML_NS, S: SVG_NS, M: MATH_NS };
    // The built-in safe default configuration ("name:attr,attr").
    const DEFAULT_LISTS = {
      H: 'a:href,hreflang,type abbr address article aside b bdi bdo blockquote:cite body br caption cite code col:span colgroup:span data:value dd del:cite,datetime dfn div dl dt em figcaption figure footer h1 h2 h3 h4 h5 h6 head header hgroup hr html i ins:cite,datetime kbd li:value main mark menu nav ol:reversed,start,type p pre q rp rt ruby s samp search section small span strong sub sup table tbody td:colspan,headers,rowspan tfoot th:abbr,colspan,headers,rowspan,scope thead time:datetime title tr u ul var wbr',
      M: 'a:href,hreflang,type math merror mfrac mi mmultiscripts mn mo:fence,form,largeop,lspace,maxsize,minsize,movablelimits,rspace,separator,stretchy,symmetric mover:accent mpadded:depth,height,lspace,voffset,width mphantom mprescripts mroot mrow ms mspace:depth,height,width msqrt mstyle msub msubsup msup mtable mtd:columnspan,rowspan mtext mtr munder:accentunder munderover:accent,accentunder semantics',
      S: 'a:href,hreflang,type circle:cx,cy,pathLength,r defs desc ellipse:cx,cy,pathLength,rx,ry foreignObject:height,width,x,y g line:pathLength,x1,x2,y1,y2 marker:markerHeight,markerUnits,markerWidth,orient,preserveAspectRatio,refX,refY,viewBox metadata path:d,pathLength polygon:pathLength,points polyline:pathLength,points rect:height,pathLength,rx,ry,width,x,y svg:height,preserveAspectRatio,viewBox,width,x,y text:dx,dy,lengthAdjust,rotate,textLength,x,y textPath:lengthAdjust,method,path,side,spacing,startOffset,textLength title tspan:dx,dy,lengthAdjust,rotate,textLength,x,y',
      attributes: 'alignment-baseline baseline-shift clip-path clip-rule color color-interpolation cursor dir direction display displaystyle dominant-baseline fill fill-opacity fill-rule font-family font-size font-size-adjust font-stretch font-style font-variant font-weight lang letter-spacing marker-end marker-mid marker-start mathbackground mathcolor mathsize opacity paint-order pointer-events scriptlevel shape-rendering stop-color stop-opacity stroke stroke-dasharray stroke-dashoffset stroke-linecap stroke-linejoin stroke-miterlimit stroke-opacity stroke-width text-anchor text-decoration text-overflow text-rendering title transform transform-origin unicode-bidi vector-effect visibility white-space word-spacing writing-mode',
    };
    let defaultConfig = null;
    const builtinDefault = () => {
      if (!defaultConfig) {
        const elements = [];
        for (const k of ['H', 'M', 'S']) {
          for (const item of DEFAULT_LISTS[k].split(' ')) {
            const [name, attrs] = item.split(':');
            elements.push({ name, namespace: NS[k], attributes: attrs ? attrs.split(',').map((a) => ({ name: a, namespace: null })) : [] });
          }
        }
        defaultConfig = {
          elements,
          processingInstructions: [],
          attributes: DEFAULT_LISTS.attributes.split(' ').map((a) => ({ name: a, namespace: null })),
          comments: false,
          dataAttributes: false,
          javascriptURLs: false,
        };
      }
      return clone(defaultConfig);
    };
    const BASELINE_REMOVE = [['base', HTML_NS], ['embed', HTML_NS], ['frame', HTML_NS], ['iframe', HTML_NS],
      ['object', HTML_NS], ['script', HTML_NS], ['script', SVG_NS], ['use', SVG_NS]].map(([name, namespace]) => ({ name, namespace }));
    const NON_REPLACEABLE = [['html', HTML_NS], ['svg', SVG_NS], ['math', MATH_NS]].map(([name, namespace]) => ({ name, namespace }));
    const NAVIGATING = [['a', HTML_NS, 'href', null], ['area', HTML_NS, 'href', null], ['base', HTML_NS, 'href', null],
      ['button', HTML_NS, 'formaction', null], ['form', HTML_NS, 'action', null], ['input', HTML_NS, 'formaction', null],
      ['a', SVG_NS, 'href', null], ['a', SVG_NS, 'href', XLINK_NS]];
    const ANIMATING = ['animate', 'animateTransform', 'set'];
    // The event handler content attributes this engine knows.
    let handlers = null;
    const eventHandlers = () => {
      if (!handlers) {
        const names = new Set();
        const protos = [G, G.Window && Window.prototype, Document.prototype, Element.prototype, G.HTMLElement && HTMLElement.prototype,
          G.SVGElement && SVGElement.prototype, G.MathMLElement && MathMLElement.prototype, G.HTMLBodyElement && HTMLBodyElement.prototype,
          G.HTMLFrameSetElement && HTMLFrameSetElement.prototype, G.HTMLMediaElement && HTMLMediaElement.prototype];
        for (const p of protos) {
          if (!p) continue;
          for (const k of Object.getOwnPropertyNames(p)) if (/^on[a-z]+$/.test(k)) names.add(k);
        }
        handlers = [...names].sort();
      }
      return handlers;
    };
    function clone(c) {
      const out = {};
      for (const k of Object.keys(c)) {
        const v = c[k];
        out[k] = Array.isArray(v) ? v.map((x) => {
          const y = Object.assign({}, x);
          if (y.attributes) y.attributes = y.attributes.map((a) => Object.assign({}, a));
          if (y.removeAttributes) y.removeAttributes = y.removeAttributes.map((a) => Object.assign({}, a));
          return y;
        }) : v;
      }
      return out;
    }
    const same = (a, b) => a.name === b.name && a.namespace === b.namespace;
    const has = (list, x) => !!list && list.some((y) => same(x, y));
    const removeFrom = (list, x) => {
      if (!list) return false;
      const i = list.findIndex((y) => same(x, y));
      if (i < 0) return false;
      list.splice(i, 1);
      return true;
    };
    const isData = (a) => a.namespace === null && a.name.startsWith('data-');
    const dedupe = (list) => {
      const out = [];
      for (const x of list) if (!has(out, x)) out.push(x);
      return out;
    };
    const fail = (what) => new TypeError(`Failed to execute '${what}' on 'Sanitizer': The provided value is not a valid sanitizer configuration item.`);
    const seq = (v, what) => {
      if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') throw fail(what);
      return Array.from(v);
    };
    const nsOf = (d, dflt) => {
      if (!('namespace' in d) || d.namespace === undefined) return dflt;
      if (d.namespace === null || d.namespace === '') return null;
      return String(d.namespace);
    };
    // Canonicalization (WebIDL conversion included).
    function canonName(x, dflt, what) {
      if (typeof x === 'string') return { name: x, namespace: dflt };
      if (x === null || (typeof x !== 'object' && typeof x !== 'function')) return { name: String(x), namespace: dflt };
      if (x.name === undefined) throw fail(what);
      return { name: String(x.name), namespace: nsOf(x, dflt) };
    }
    const canonAttr = (x, what) => canonName(x, null, what);
    function canonElement(x, what, withAttrs) {
      const r = canonName(x, HTML_NS, what);
      if (withAttrs && x !== null && typeof x === 'object') {
        if (x.attributes !== undefined) r.attributes = seq(x.attributes, what).map((a) => canonAttr(a, what));
        if (x.removeAttributes !== undefined) r.removeAttributes = seq(x.removeAttributes, what).map((a) => canonAttr(a, what));
      }
      if (withAttrs && !r.attributes && !r.removeAttributes) r.removeAttributes = [];
      return r;
    }
    function canonPI(x, what) {
      if (x !== null && typeof x === 'object') {
        if (x.target === undefined) throw fail(what);
        return { target: String(x.target) };
      }
      return { target: String(x) };
    }
    function canonicalize(input, permissive) {
      if (input === undefined || input === null) input = {};
      if (typeof input !== 'object' && typeof input !== 'function') throw new TypeError("Failed to construct 'Sanitizer': The provided value is not of type 'SanitizerConfig'.");
      const what = 'Sanitizer';
      const c = {};
      const get = (k) => input[k];
      const elements = get('elements');
      const removeElements = get('removeElements');
      const replace = get('replaceWithChildrenElements');
      const pis = get('processingInstructions');
      const removePis = get('removeProcessingInstructions');
      const attributes = get('attributes');
      const removeAttributes = get('removeAttributes');
      const comments = get('comments');
      const dataAttributes = get('dataAttributes');
      const js = get('javascriptURLs');
      if (elements !== undefined) c.elements = seq(elements, what).map((e) => canonElement(e, what, true));
      if (removeElements !== undefined) c.removeElements = seq(removeElements, what).map((e) => canonElement(e, what, false));
      if (replace !== undefined) c.replaceWithChildrenElements = seq(replace, what).map((e) => canonElement(e, what, false));
      if (pis !== undefined) c.processingInstructions = seq(pis, what).map((p) => canonPI(p, what));
      if (removePis !== undefined) c.removeProcessingInstructions = seq(removePis, what).map((p) => canonPI(p, what));
      if (attributes !== undefined) c.attributes = seq(attributes, what).map((a) => canonAttr(a, what));
      if (removeAttributes !== undefined) c.removeAttributes = seq(removeAttributes, what).map((a) => canonAttr(a, what));
      if (comments !== undefined) c.comments = !!comments;
      if (dataAttributes !== undefined) c.dataAttributes = !!dataAttributes;
      if (js !== undefined) c.javascriptURLs = !!js;
      if (!c.elements && !c.removeElements) c.removeElements = [];
      if (!c.attributes && !c.removeAttributes) c.removeAttributes = [];
      if (!c.processingInstructions && !c.removeProcessingInstructions) {
        if (permissive) c.removeProcessingInstructions = [];
        else c.processingInstructions = [];
      }
      if (c.comments === undefined) c.comments = permissive;
      if (c.attributes && c.dataAttributes === undefined) c.dataAttributes = permissive;
      if (c.javascriptURLs === undefined) c.javascriptURLs = permissive;
      return c;
    }
    const dupes = (list) => !!list && list.some((x, i) => list.findIndex((y) => same(x, y)) !== i);
    const dupeTargets = (list) => !!list && list.some((x, i) => list.findIndex((y) => y.target === x.target) !== i);
    const meets = (a, b) => !!a && !!b && a.some((x) => has(b, x));
    function valid(c) {
      if (c.elements && c.removeElements) return false;
      if (c.processingInstructions && c.removeProcessingInstructions) return false;
      if (c.attributes && c.removeAttributes) return false;
      if (dupes(c.elements || c.removeElements) || dupes(c.replaceWithChildrenElements)) return false;
      if (dupeTargets(c.processingInstructions || c.removeProcessingInstructions)) return false;
      if (dupes(c.attributes || c.removeAttributes)) return false;
      if (c.replaceWithChildrenElements) {
        if (c.replaceWithChildrenElements.some((e) => has(NON_REPLACEABLE, e))) return false;
        if (meets(c.replaceWithChildrenElements, c.elements || c.removeElements)) return false;
      }
      if (c.attributes) {
        for (const e of c.elements || []) {
          if (dupes(e.attributes) || dupes(e.removeAttributes)) return false;
          if (meets(e.attributes, c.attributes)) return false;
          if (e.removeAttributes && !e.removeAttributes.every((a) => has(c.attributes, a))) return false;
          if (c.dataAttributes && e.attributes && e.attributes.some(isData)) return false;
        }
        if (c.dataAttributes && c.attributes.some(isData)) return false;
      } else {
        for (const e of c.elements || []) {
          if (e.attributes && e.removeAttributes) return false;
          if (dupes(e.attributes) || dupes(e.removeAttributes)) return false;
          if (meets(e.attributes, c.removeAttributes) || meets(e.removeAttributes, c.removeAttributes)) return false;
        }
        if (c.dataAttributes !== undefined) return false;
      }
      return true;
    }
    function configure(input, permissive) {
      const c = canonicalize(input, permissive);
      if (!valid(c)) throw new TypeError("Failed to construct 'Sanitizer': The configuration is not valid.");
      return c;
    }
    // "Remove an element / attribute from a sanitizer config".
    function removeElementFrom(c, el) {
      const modified = removeFrom(c.replaceWithChildrenElements, el);
      if (c.elements) {
        if (removeFrom(c.elements, el)) return true;
        return modified;
      }
      if (has(c.removeElements, el)) return modified;
      c.removeElements.push(el);
      return true;
    }
    function removeAttributeFrom(c, at) {
      if (c.attributes) {
        let modified = removeFrom(c.attributes, at);
        for (const e of c.elements || []) {
          if (removeFrom(e.attributes, at)) modified = true;
          if (removeFrom(e.removeAttributes, at)) modified = true;
        }
        return modified;
      }
      if (has(c.removeAttributes, at)) return false;
      for (const e of c.elements || []) {
        removeFrom(e.attributes, at);
        removeFrom(e.removeAttributes, at);
      }
      c.removeAttributes.push(at);
      return true;
    }
    function removeUnsafe(c) {
      let result = false;
      for (const e of BASELINE_REMOVE) if (removeElementFrom(c, Object.assign({}, e))) result = true;
      for (const name of eventHandlers()) if (removeAttributeFrom(c, { name, namespace: null })) result = true;
      if (c.javascriptURLs) {
        c.javascriptURLs = false;
        result = true;
      }
      return result;
    }
    // "Compare sanitizer items": null namespace first, then namespace,
    // then name, in code units.
    const cmp = (a, b) => {
      if (a.namespace !== b.namespace) {
        if (a.namespace === null) return -1;
        if (b.namespace === null) return 1;
        return a.namespace < b.namespace ? -1 : 1;
      }
      return a.name < b.name ? -1 : a.name > b.name ? 1 : 0;
    };
    const configs = new WeakMap();
    const configOf = (s) => {
      const c = configs.get(s);
      if (!c) throw new TypeError('Illegal invocation');
      return c;
    };
    class Sanitizer {
      constructor(configuration = 'default') {
        let input = configuration;
        if (typeof input === 'string') {
          if (input !== 'default') throw new TypeError(`Failed to construct 'Sanitizer': The provided value '${input}' is not a valid enum value of type SanitizerPresets.`);
          input = builtinDefault();
        }
        configs.set(this, configure(input, true));
      }
      get() {
        const c = clone(configOf(this));
        if (c.elements) {
          for (const e of c.elements) {
            if (e.attributes) e.attributes.sort(cmp);
            if (e.removeAttributes) e.removeAttributes.sort(cmp);
          }
          c.elements.sort(cmp);
        } else {
          c.removeElements.sort(cmp);
        }
        if (c.replaceWithChildrenElements) c.replaceWithChildrenElements.sort(cmp);
        const t = (a, b) => (a.target < b.target ? -1 : a.target > b.target ? 1 : 0);
        if (c.processingInstructions) c.processingInstructions.sort(t);
        else c.removeProcessingInstructions.sort(t);
        if (c.attributes) c.attributes.sort(cmp);
        else c.removeAttributes.sort(cmp);
        return c;
      }
      allowElement(element) {
        const c = configOf(this);
        const el = canonElement(element, 'allowElement', true);
        if (c.elements) {
          let modified = removeFrom(c.replaceWithChildrenElements, el);
          if (c.attributes) {
            if (el.attributes) {
              el.attributes = dedupe(el.attributes).filter((a) => !has(c.attributes, a) && !(c.dataAttributes && isData(a)));
            }
            if (el.removeAttributes) el.removeAttributes = dedupe(el.removeAttributes).filter((a) => has(c.attributes, a));
          } else {
            if (el.attributes && el.removeAttributes) return modified;
            if (el.attributes) el.attributes = dedupe(el.attributes).filter((a) => !has(c.removeAttributes, a));
            if (el.removeAttributes) el.removeAttributes = dedupe(el.removeAttributes).filter((a) => !has(c.removeAttributes, a));
          }
          const i = c.elements.findIndex((e) => same(e, el));
          if (i < 0) {
            c.elements.push(el);
            return true;
          }
          const cur = c.elements[i];
          const eq = (x, y) => (x === undefined && y === undefined) ||
            (!!x && !!y && x.length === y.length && x.every((a, j) => same(a, y[j])));
          if (eq(cur.attributes, el.attributes) && eq(cur.removeAttributes, el.removeAttributes)) return modified;
          c.elements[i] = el;
          return true;
        }
        if ((el.attributes && el.attributes.length) || (el.removeAttributes && el.removeAttributes.length)) return false;
        const modified = removeFrom(c.replaceWithChildrenElements, el);
        if (!has(c.removeElements, el)) return modified;
        removeFrom(c.removeElements, el);
        return true;
      }
      removeElement(element) {
        return removeElementFrom(configOf(this), canonElement(element, 'removeElement', false));
      }
      replaceElementWithChildren(element) {
        const c = configOf(this);
        const el = canonElement(element, 'replaceElementWithChildren', false);
        if (has(NON_REPLACEABLE, el)) return false;
        let modified = false;
        if (removeFrom(c.elements, el)) modified = true;
        if (removeFrom(c.removeElements, el)) modified = true;
        if (!c.replaceWithChildrenElements) c.replaceWithChildrenElements = [];
        if (has(c.replaceWithChildrenElements, el)) return modified;
        c.replaceWithChildrenElements.push(el);
        return true;
      }
      allowProcessingInstruction(pi) {
        const c = configOf(this);
        const p = canonPI(pi, 'allowProcessingInstruction');
        if (c.processingInstructions) {
          if (c.processingInstructions.some((x) => x.target === p.target)) return false;
          c.processingInstructions.push(p);
          return true;
        }
        const i = c.removeProcessingInstructions.findIndex((x) => x.target === p.target);
        if (i < 0) return false;
        c.removeProcessingInstructions.splice(i, 1);
        return true;
      }
      removeProcessingInstruction(pi) {
        const c = configOf(this);
        const p = canonPI(pi, 'removeProcessingInstruction');
        if (c.processingInstructions) {
          const i = c.processingInstructions.findIndex((x) => x.target === p.target);
          if (i < 0) return false;
          c.processingInstructions.splice(i, 1);
          return true;
        }
        if (c.removeProcessingInstructions.some((x) => x.target === p.target)) return false;
        c.removeProcessingInstructions.push(p);
        return true;
      }
      allowAttribute(attribute) {
        const c = configOf(this);
        const at = canonAttr(attribute, 'allowAttribute');
        if (c.attributes) {
          if (c.dataAttributes && isData(at)) return false;
          if (has(c.attributes, at)) return false;
          for (const e of c.elements || []) {
            removeFrom(e.attributes, at);
            removeFrom(e.removeAttributes, at);
          }
          c.attributes.push(at);
          return true;
        }
        return removeFrom(c.removeAttributes, at);
      }
      removeAttribute(attribute) {
        return removeAttributeFrom(configOf(this), canonAttr(attribute, 'removeAttribute'));
      }
      setComments(allow) {
        const c = configOf(this);
        allow = !!allow;
        if (c.comments === allow) return false;
        c.comments = allow;
        return true;
      }
      setDataAttributes(allow) {
        const c = configOf(this);
        allow = !!allow;
        if (!c.attributes || c.dataAttributes === allow) return false;
        if (allow) {
          for (const e of c.elements || []) if (e.attributes) e.attributes = e.attributes.filter((a) => !isData(a));
          c.attributes = c.attributes.filter((a) => !isData(a));
        }
        c.dataAttributes = allow;
        return true;
      }
      setJavascriptURLs(allow) {
        const c = configOf(this);
        allow = !!allow;
        if (c.javascriptURLs === allow) return false;
        c.javascriptURLs = allow;
        return true;
      }
      removeUnsafe() {
        return removeUnsafe(configOf(this));
      }
    }
    Object.defineProperty(Sanitizer.prototype, Symbol.toStringTag, { value: 'Sanitizer', configurable: true });
    Object.defineProperty(G, 'Sanitizer', { value: Sanitizer, writable: true, configurable: true, enumerable: false });

    // "Get a sanitizer config from options".
    function configFromOptions(options, safe) {
      let input;
      const o = options === undefined || options === null ? {} : options;
      if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError('The provided options are not an object.');
      if (o.sanitizer !== undefined) input = o.sanitizer;
      else if (!safe) return null;
      else input = 'default';
      if (typeof input === 'string') {
        if (input !== 'default') throw new TypeError(`The provided value '${input}' is not a valid enum value of type SanitizerPresets.`);
        input = builtinDefault();
      } else if (configs.has(input)) {
        input = clone(configs.get(input));
      }
      const c = configure(input, !safe);
      if (safe) removeUnsafe(c);
      return c;
    }
    const jsURL = (v) => {
      try {
        return new URL(v).protocol === 'javascript:';
      } catch (e) {
        return false;
      }
    };
    // "Check if a sanitizer config allows an attribute".
    function attributeAllowed(c, el, attr) {
      const an = { name: attr.localName, namespace: attr.namespaceURI };
      const en = { name: el.localName, namespace: el.namespaceURI };
      const entry = c.elements ? c.elements.find((e) => same(e, en)) : undefined;
      if (entry && has(entry.removeAttributes, an)) return false;
      if (c.attributes) {
        if (!has(c.attributes, an) && !has(entry && entry.attributes, an) &&
            !(an.namespace === null && an.name.startsWith('data-') && c.dataAttributes)) return false;
      } else {
        if (entry && entry.attributes && !has(entry.attributes, an)) return false;
        if (!(entry && entry.attributes) && has(c.removeAttributes, an)) return false;
      }
      if (c.javascriptURLs) return true;
      const v = attr.value;
      if (NAVIGATING.some(([e, ens, a, ans]) => e === en.name && ens === en.namespace && a === an.name && ans === an.namespace) && jsURL(v)) return false;
      if (en.namespace === MATH_NS && an.name === 'href' && (an.namespace === null || an.namespace === XLINK_NS) && jsURL(v)) return false;
      if (en.namespace === SVG_NS && ANIMATING.includes(en.name) && an.name === 'attributeName' && an.namespace === null &&
          (v === 'href' || v === 'xlink:href')) return false;
      return true;
    }
    function elementAction(c, el) {
      const en = { name: el.localName, namespace: el.namespaceURI };
      if (has(c.replaceWithChildrenElements, en)) return 'replace';
      if (c.elements) return has(c.elements, en) ? 'keep' : 'remove';
      return has(c.removeElements, en) ? 'remove' : 'keep';
    }
    // "Sanitize core": filters the children of `node` in place.
    function sanitizeNode(node, c) {
      for (const child of Array.from(node.childNodes)) {
        switch (child.nodeType) {
          case 3: case 4:
            break;
          case 8:
            if (!c.comments) child.remove();
            break;
          case 7: {
            const ok = c.processingInstructions
              ? c.processingInstructions.some((p) => p.target === child.target)
              : !c.removeProcessingInstructions.some((p) => p.target === child.target);
            if (!ok) child.remove();
            break;
          }
          case 1: {
            const action = elementAction(c, child);
            if (action === 'remove') {
              child.remove();
              break;
            }
            if (action === 'replace') {
              sanitizeNode(child, c);
              if (child.localName === 'template' && child.namespaceURI === HTML_NS) sanitizeNode(child.content, c);
              const kids = Array.from(child.childNodes);
              for (const k of kids) node.insertBefore(k, child);
              child.remove();
              break;
            }
            for (const a of Array.from(child.attributes)) {
              if (!attributeAllowed(c, child, a)) child.removeAttributeNode(a);
            }
            if (child.localName === 'template' && child.namespaceURI === HTML_NS && child.content) sanitizeNode(child.content, c);
            if (child.shadowRoot) sanitizeNode(child.shadowRoot, c);
            sanitizeNode(child, c);
            break;
          }
          default:
            child.remove();
        }
      }
    }
    // Parses `html` as a fragment for a context like `context` (in an
    // inert document) and returns the node holding the result.
    // The safe variants parse in an inert document; the unsafe ones in
    // the target's (its quirks mode and scripting flag apply).
    function parseFragment(context, html, safe) {
      const d = safe ? document.implementation.createHTMLDocument('') : context.ownerDocument;
      const ctx = d.createElementNS(context.namespaceURI, context.localName);
      unsafeSet.call(ctx, html);
      return ctx.localName === 'template' && ctx.namespaceURI === HTML_NS ? ctx.content : ctx;
    }
    function filterAndSet(target, context, html, c, safe) {
      // The safe variant leaves script elements alone.
      if (safe && context.localName === 'script' && (context.namespaceURI === HTML_NS || context.namespaceURI === SVG_NS)) return;
      const holder = parseFragment(context, html, safe);
      if (c) sanitizeNode(holder, c);
      const into = target.localName === 'template' && target.namespaceURI === HTML_NS ? target.content : target;
      into.replaceChildren(...Array.from(holder.childNodes));
    }
    const EP = Element.prototype;
    const unsafeSet = EP.setHTMLUnsafe;
    const SRP = G.ShadowRoot && ShadowRoot.prototype;
    const unsafeSetShadow = SRP && SRP.setHTMLUnsafe;
    const def = (o, name, value) => Object.defineProperty(o, name, { value, writable: true, configurable: true, enumerable: true });
    if (typeof unsafeSet === 'function') {
      def(EP, 'setHTML', { setHTML(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'setHTML': 1 argument required, but only 0 present.`);
        const c = configFromOptions(options, true);
        filterAndSet(this, this, String(html), c, true);
      } }.setHTML);
      def(EP, 'setHTMLUnsafe', { setHTMLUnsafe(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'setHTMLUnsafe': 1 argument required, but only 0 present.`);
        const c = configFromOptions(options, false);
        if (!c) return unsafeSet.call(this, html);
        filterAndSet(this, this, String(html), c);
      } }.setHTMLUnsafe);
      if (SRP && typeof unsafeSetShadow === 'function') {
        def(SRP, 'setHTML', { setHTML(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'setHTML': 1 argument required, but only 0 present.`);
          const c = configFromOptions(options, true);
          filterAndSet(this, this.host, String(html), c, true);
        } }.setHTML);
        def(SRP, 'setHTMLUnsafe', { setHTMLUnsafe(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'setHTMLUnsafe': 1 argument required, but only 0 present.`);
          const c = configFromOptions(options, false);
          if (!c) return unsafeSetShadow.call(this, html);
          filterAndSet(this, this.host, String(html), c);
        } }.setHTMLUnsafe);
      }
    }
    const parseUnsafe = Document.parseHTMLUnsafe;
    if (typeof parseUnsafe === 'function') {
      def(Document, 'parseHTML', { parseHTML(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'parseHTML': 1 argument required, but only 0 present.`);
        const c = configFromOptions(options, true);
        const d = parseUnsafe.call(Document, String(html));
        sanitizeNode(d, c);
        return d;
      } }.parseHTML);
      def(Document, 'parseHTMLUnsafe', { parseHTMLUnsafe(html, options = {}) {
        if (arguments.length < 1) throw new TypeError(`Failed to execute 'parseHTMLUnsafe': 1 argument required, but only 0 present.`);
        const c = configFromOptions(options, false);
        const d = parseUnsafe.call(Document, html);
        if (c) sanitizeNode(d, c);
        return d;
      } }.parseHTMLUnsafe);
    }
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
