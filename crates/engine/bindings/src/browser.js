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
  class PermissionStatus extends EventTarget {
    constructor(token, name) {
      if (token !== TOKEN) illegal();
      super();
      this._name = name;
      this._state = stateOf(name);
    }
    get name() { return this._name; }
    get state() { return this._state; }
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
      const now = stateOf(s._name);
      if (now !== s._state) {
        s._state = now;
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
  if (G.Navigator && G.EventTarget && !('mediaDevices' in Navigator.prototype)) {
    const notAllowed = () => Promise.reject(new DOMException('Permission denied', 'NotAllowedError'));
    class MediaDevices extends EventTarget {
      constructor(token) { if (token !== TOKEN) illegal(); super(); }
      enumerateDevices() { return Promise.resolve([]); }
      getSupportedConstraints() { return {}; }
      getUserMedia() { return notAllowed(); }
      getDisplayMedia() { return notAllowed(); }
    }
    handler(MediaDevices.prototype, 'devicechange');
    tag(MediaDevices, 'MediaDevices');
    global('MediaDevices', MediaDevices);
    const devices = new MediaDevices(TOKEN);
    getter(Navigator.prototype, 'mediaDevices', function () { return G.isSecureContext ? devices : undefined; });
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

  // ------------------------------------------------------------ print()
  // https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#printing
  {
    const owner = Object.prototype.hasOwnProperty.call(G, 'print') || !G.Window ? G : Window.prototype;
    let printing = false;
    method(owner, 'print', function print() {
      if (printing) return;
      printing = true;
      G.dispatchEvent(new Event('beforeprint'));
      const done = () => {
        printing = false;
        G.dispatchEvent(new Event('afterprint'));
      };
      if (!N.request('print', null, done)) done();
    });
  }
})
